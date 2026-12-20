//! VM execution: the per-frame interpreter loop, binary/unary operators, and the
//! call/construct/closure machinery.

use crate::reg::REG_WINDOW;
use std::cell::RefCell;
use std::rc::Rc;

use crate::bytecode::{CmpOp, Const, FuncKind, KOp, Op, UpvalueSource, KWIN, KWIN_MASK};
use crate::value::*;
use crate::vm::*;

/// The outcome of a [`crate::reg::ROp::Switch`] for `v`: the arm of the
/// first case constant strictly equal to it, or the default. Only a number
/// can equal a number constant and only a string a string constant.
#[inline(never)]
fn switch_arm(t: &crate::reg::SwitchTable, v: &Value, consts: &[Const]) -> crate::reg::SwitchArm {
    match v {
        Value::Number(x) => {
            let i = *x as usize;
            if i < t.dense.len() && i as f64 == *x {
                t.dense[i]
            } else {
                t.nums
                    .iter()
                    .find(|(k, _)| k == x)
                    .map_or(t.default, |(_, arm)| *arm)
            }
        }
        Value::String(x) => t
            .strs
            .iter()
            .find(|(k, _)| matches!(&consts[*k as usize], Const::String(k) if x == k))
            .map_or(t.default, |(_, arm)| *arm),
        _ => t.default,
    }
}

/// Any comparison of two Numbers. The loose and strict forms agree on
/// Numbers, and a NaN operand makes every ordering false, as IEEE compares
/// already do.
#[inline(always)]
fn cmp_numbers(cmp: CmpOp, x: f64, y: f64) -> bool {
    match cmp {
        CmpOp::Eq | CmpOp::StrictEq => x == y,
        CmpOp::Ne | CmpOp::StrictNe => x != y,
        CmpOp::Lt => x < y,
        CmpOp::Gt => x > y,
        CmpOp::Le => x <= y,
        CmpOp::Ge => x >= y,
    }
}

/// What [`Vm::call_direct_reg`] did with a call: ran it to completion, or
/// prepared the callee's frame for the register loop to run in place.
enum DirectCall {
    Done(Result<Value, Value>),
    Enter(Box<Frame>),
}

/// Peek a call op's callee: `Some(bf)` when it is a PLAIN bytecode function —
/// synchronous, not a generator, not a class constructor — i.e. the class the
/// interpreter can run via [`Vm::call_direct`] without any of the generic
/// path's special-casing. Everything else (native, bound, proxy, async,
/// generator, class ctor, non-callable) returns `None` and takes the generic
/// path, which owns the error reporting for the non-callable case.
#[inline]
fn peek_plain_bytecode(v: &Value) -> Option<Rc<BytecodeFunction>> {
    if let Value::Object(o) = v {
        if let Internal::Function(FunctionInner::Bytecode(bf)) = &o.borrow().internal {
            let k = bf.proto.kind;
            if !bf.is_class_ctor && !k.is_generator() && !k.is_async() {
                return Some(bf.clone());
            }
        }
    }
    None
}

/// The guard of an expanded call ([`crate::reg::ROp::InlineCall`]):
/// whether `callee` runs the body that was copied, over the same captured
/// variables the copy reads through `caller`'s.
#[inline(always)]
fn inline_guard(
    site: Option<&crate::reg::InlineSite>,
    callee: &Value,
    caller: &Rc<BytecodeFunction>,
    cells: &[Rc<RefCell<Value>>],
) -> bool {
    let (Some(site), Value::Object(o)) = (site, callee) else {
        return false;
    };
    let me = Rc::as_ptr(caller) as usize;
    if site.seen_obj.get() == (o.ptr_id(), me, crate::gc::slot_epoch()) && site.cell_ups == 0 {
        return true;
    }
    inline_guard_obj(site, *o, caller, cells)
}

/// [`inline_guard`] past its object check: look at the function the
/// object holds.
#[inline(never)]
fn inline_guard_obj(
    site: &crate::reg::InlineSite,
    o: JsObject,
    caller: &Rc<BytecodeFunction>,
    cells: &[Rc<RefCell<Value>>],
) -> bool {
    let b = o.borrow();
    let Internal::Function(FunctionInner::Bytecode(bf)) = &b.internal else {
        return false;
    };
    let hit = site.seen_at.get() == (Rc::as_ptr(bf) as usize, Rc::as_ptr(caller) as usize);
    let ok = if hit {
        site.cell_ups == 0 || inline_ups_match(&site.ups[..site.cell_ups], bf, caller, cells)
    } else {
        inline_guard_full(site, bf, caller, cells)
    };
    if ok {
        site.seen_obj.set((
            o.ptr_id(),
            Rc::as_ptr(caller) as usize,
            crate::gc::slot_epoch(),
        ));
    }
    ok
}

/// [`inline_guard`] for a callee and caller it has not just seen: check
/// everything, and remember the pair when it passes.
#[inline(never)]
fn inline_guard_full(
    site: &crate::reg::InlineSite,
    bf: &Rc<BytecodeFunction>,
    caller: &Rc<BytecodeFunction>,
    cells: &[Rc<RefCell<Value>>],
) -> bool {
    let Some(proto) = site.proto.get() else {
        return false;
    };
    let ok = Rc::ptr_eq(bf.proto.get(), proto)
        && bf.captured_with.is_empty()
        && bf.captured_priv_env.is_none()
        && inline_ups_match(&site.ups, bf, caller, cells);
    if ok {
        *site.seen.borrow_mut() = (Rc::downgrade(bf), Rc::downgrade(caller));
        site.seen_at
            .set((Rc::as_ptr(bf) as usize, Rc::as_ptr(caller) as usize));
    }
    ok
}

/// Whether each `(callee upvalue, caller variable)` pair holds one cell.
#[inline]
fn inline_ups_match(
    ups: &[(u32, u32)],
    bf: &BytecodeFunction,
    caller: &BytecodeFunction,
    cells: &[Rc<RefCell<Value>>],
) -> bool {
    ups.iter().all(|&(c, a)| {
        let mine = if a & crate::inline::UP_CELL != 0 {
            cells.get((a & !crate::inline::UP_CELL) as usize)
        } else {
            caller.upvalues.get(a as usize)
        };
        match (bf.upvalues.get(c as usize), mine) {
            (Some(x), Some(y)) => Rc::ptr_eq(x, y),
            _ => false,
        }
    })
}

/// Whether position entry `p` is an op of the copy expanded at `site`, or of
/// a copy expanded inside it.
fn inline_pos_within(reg: &crate::reg::RegProto, mut p: Option<u32>, site: u32) -> bool {
    while let Some(q) = p.filter(|&q| q != crate::reg::NO_POS && q & crate::reg::INLINE_POS != 0) {
        let Some(&(t, _)) = reg.inline_pos.get((q & !crate::reg::INLINE_POS) as usize) else {
            return false;
        };
        if t == site {
            return true;
        }
        p = reg.inlines.get(t as usize).map(|s| s.call_pos);
    }
    false
}

/// Peek a call op's callee: the Rust closure when it is a native function,
/// with the builtin it is (see [`NativeKind`]).
#[inline]
fn peek_native(v: &Value) -> Option<(NativeFn, NativeKind)> {
    if let Value::Object(o) = v {
        if let Internal::Function(FunctionInner::Native(nf)) = &o.borrow().internal {
            return Some((nf.func.clone(), nf.kind));
        }
    }
    None
}

/// The builtin `v` is, when it is a native function.
#[inline]
fn native_kind(v: &Value) -> NativeKind {
    if let Value::Object(o) = v {
        if let Internal::Function(FunctionInner::Native(nf)) = &o.borrow().internal {
            return nf.kind;
        }
    }
    NativeKind::Other
}

/// Outcome of one array-HOF batch run ([`Vm::hof_batch`], `jit` feature):
/// the whole loop completed natively, or it bailed at `index` and the
/// caller's generic loop resumes there, or the cooperative interrupt
/// latched (the op budget is already zeroed; the caller raises the
/// standard RangeError).
#[cfg(feature = "jit")]
pub(crate) enum HofBatchOut {
    /// Ran to the end. Carries the final accumulator (`reduce`; 0.0
    /// otherwise).
    Done(f64),
    /// Bailed before finishing: resume the generic loop at `index` with
    /// `acc` (the output array already holds everything before `index`).
    Resume { index: f64, acc: f64 },
    /// EARLY-EXIT modes (`some`/`every`/`find`): the search hit at `index`.
    Found { index: f64 },
    /// The cooperative interrupt latched mid-batch.
    Interrupted,
}

/// A callback prepared once per native higher-order invocation — the
/// invocation-invariant slice of the `run_fn_kernel` entry guard plus the
/// register buffer, hoisted out of the per-element call. Built by
/// [`Vm::prepare_kernel_callback`], executed by [`Vm::exec_prepared_kernel`].
pub(crate) struct PreparedKernel {
    bf: Rc<BytecodeFunction>,
    /// Kernel register window (fixed size; masked, bounds-check-free access).
    regs: [f64; crate::bytecode::KWIN],
    /// Back-edge interrupt poll counter (cadence spans calls).
    poll: u32,
    interrupt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Compiled form of the callback's kernel, resolved ONCE here instead of
    /// per call (`jit` feature, tier enabled): the kernel is fixed for the
    /// prepared handle's lifetime, so the per-activation lookup + identity
    /// check `native_for` performs per call is invocation-invariant too.
    #[cfg(feature = "jit")]
    native: Option<crate::jit::NativeKernel>,
}

/// A plain bytecode function a native calls back once per element,
/// looked at once ([`Vm::prepare_lean_callee`]).
pub(crate) struct LeanCallee {
    obj: JsObject,
    bf: Rc<BytecodeFunction>,
}

/// Whether a call of `bf` may enter a pooled frame without the general
/// entry: not a class constructor (whose call throws), a generator or an
/// async function, and with no function kernel.
#[inline(always)]
fn lean_callable(bf: &BytecodeFunction) -> bool {
    let kind = bf.proto.kind;
    !(bf.is_class_ctor || kind.is_generator() || kind.is_async() || bf.proto.fn_kernel.is_some())
}

/// Control-flow outcome of a register-mode completion dispatch (the
/// register tier neither suspends nor delegates, so this is `Ctl` minus
/// those arms).
enum RegCtl {
    Jump(usize),
    Return(Value),
}

/// Control-flow signal from a single opcode step.
enum Ctl {
    Next,
    Jump(usize),
    Return(Value),
    /// A direct JS→JS call whose callee frame is ready to run. The frame
    /// loop — the only place that owns the caller's frame box — parks the
    /// caller where the collector can trace it, runs the callee, and pushes
    /// the result.
    Call(Box<Frame>),
    Await(Value),
    Yield(Value),
    YieldStar(Value),
    GeneratorStart,
}

/// One slot-verified global identity check for a cached [`RecFamily`]:
/// `globals.props` slot `slot` must still carry `key` as a plain data
/// property holding the very closure `funcs[func]`. Insertion slots are
/// stable under value writes and appends, so a hit costs an indexed read +
/// two pointer compares — no hashing; a restructured table or a rebound
/// name fails the key/identity match and the family re-resolves from
/// scratch (today's full path).
pub(crate) struct RecGlobalCheck {
    key: PropertyKey,
    slot: u32,
    func: u8,
}

/// A resolved recursion FAMILY for the windowed recursive-kernel executor
/// ([`Vm::run_fn_kernel_rec`]), cached on the Vm keyed by the entry
/// closure's identity (`funcs[0]`). Everything here is a pure function of
/// the member closures (immutable protos) plus the recorded identity
/// checks, so a validated hit skips resolution entirely: the per-activation
/// cost drops from half a dozen table allocations + O(code) scans per
/// member to O(members) pointer compares. Holding member closures alive
/// across activations is the same retention class as the prototype-holder
/// inline caches ([`crate::bytecode::IcEntry`]); the cache is bounded and
/// eviction is only ever a perf event, never observable.
pub(crate) struct RecFamily {
    /// The family members; `funcs[0]` is the entry closure (cache key).
    pub(crate) funcs: Vec<Rc<BytecodeFunction>>,
    /// `callee_map[j][c]` = `funcs` index for member `j`'s `SelfCall`
    /// callee `c` (`c = 0` is `j` itself; `c = 1 + i` is `rec.globals[i]`;
    /// `c = 1 + globals.len() + j2` is `rec.upvalues[j2]`'s resolution).
    pub(crate) callee_map: Vec<Vec<u8>>,
    /// Per-member register-window size.
    /// Per-member (register, argument index) entry loads.
    pub(crate) arg_slots: Vec<Vec<(usize, usize)>>,
    /// Per-member (register, upvalue index, snapshot) — the VALUE is
    /// refreshed on every activation (cells can change between calls, never
    /// during one).
    uv_snaps: Vec<Vec<(usize, u32, f64)>>,
    /// The upvalue snapshots FLATTENED, member-major in `uv_snaps` order —
    /// the table the `jit` tier's compiled members read their upvalue
    /// registers from (`JitCtx::rec_uv`); refreshed alongside `uv_snaps`.
    pub(crate) uv_flat: Vec<f64>,
    /// Every global binding the family's guard depends on.
    global_checks: Vec<RecGlobalCheck>,
    /// (member, upvalue index, resolved member) upvalue CALLEES: the cell
    /// at member `m`'s upvalue `u` must hold `funcs[resolved]` — the
    /// per-activation re-verification of function-scoped self/mutual
    /// recursion (a reassigned cell declines to the generic path).
    upval_checks: Vec<(u8, u32, u8)>,
    /// Members whose kernels use `Math` intrinsics (canonicals re-verified
    /// per activation).
    math_members: Vec<u8>,
    /// The family's uniform `Ret` register type.
    pub(crate) ret_bool: bool,
    /// The family's compiled native code, cached after the first
    /// `native_for_family` success: the code was compiled against exactly
    /// this family's members and callee map (which travel together with it
    /// through the park/take cache), so later calls skip the per-call
    /// identity re-checks entirely — `validate_rec_family` already
    /// re-verifies every dynamic fact.
    #[cfg(feature = "jit")]
    pub(crate) native: Option<crate::jit::NativeKernel>,
}

/// Outcome of a kernel activation attempt for the caller's tier to act on:
/// the STACK tier maps `Declined` to `step(fallback)` and `Resume(ip)` to
/// `Ctl::Jump`; the REGISTER tier falls through to the translated fallback
/// twin on `Declined` and jumps to the mapped register pc on `Resume`.
pub(crate) enum KStep {
    Declined,
    Resume(u32),
}

/// Consecutive-net bail count at which a loop kernel's guard gives up (see
/// `Kernel::futile`). Small enough that an object-array glue loop stops
/// paying the per-iteration guard+bail cycle almost immediately; the −1
/// decay per clean exit keeps healthy numeric kernels (rare warm-up bails)
/// pinned at zero.
pub(crate) const KERNEL_FUTILITY_LATCH: u8 = 16;

impl Vm {
    // =====================================================================
    // Calling
    // =====================================================================

    /// Call `func` with `this` and `args`. Never suspends the caller: async
    /// callees return a promise, generator callees return a generator object.
    pub fn call(&mut self, func: Value, this: Value, args: &[Value]) -> Result<Value, Value> {
        if self.at_host_level() {
            // The embedder is calling: whatever comes back is a handle the
            // collector cannot otherwise see.
            self.gc_block += 1;
            let r = self.call(func, this, args);
            self.gc_block -= 1;
            match &r {
                Ok(v) | Err(v) => self.pin_for_host(v),
            }
            return r;
        }
        if let Value::Object(o) = &func {
            let o = *o;
            // One look at the callee says what it is and takes what running
            // it needs; a native or bytecode function is then called from
            // here, under the same depth guard and collection block
            // `call_object` applies.
            enum Disp {
                Native(NativeFn),
                Bytecode(Rc<BytecodeFunction>),
                Bound,
                Proxy(bool),
                NotCallable,
            }
            let disp = match &o.borrow().internal {
                Internal::Function(FunctionInner::Native(nf)) => Disp::Native(nf.func.clone()),
                Internal::Function(FunctionInner::Bytecode(bf)) => Disp::Bytecode(bf.clone()),
                Internal::Function(FunctionInner::Bound(_)) => Disp::Bound,
                // A callable Proxy ([[Call]] forwards to the apply trap /
                // target).
                Internal::Proxy(p) => Disp::Proxy(p.callable),
                _ => Disp::NotCallable,
            };
            match disp {
                Disp::Native(_) | Disp::Bytecode(_) => {
                    self.call_depth += 1;
                    if self.call_depth > self.max_call_depth {
                        self.call_depth -= 1;
                        return Err(self.throw_range("Maximum call stack size exceeded"));
                    }
                    self.gc_block += 1;
                    let r = match disp {
                        Disp::Native(f) => f(self, this, args),
                        Disp::Bytecode(bf) => self.call_bytecode_blocked(&o, bf, this, args),
                        _ => unreachable!(),
                    };
                    self.gc_block -= 1;
                    self.call_depth -= 1;
                    return r;
                }
                Disp::Bound => return self.call_object(&o, this, args, Value::Undefined),
                Disp::Proxy(true) => return self.proxy_call(&o, this, args),
                Disp::Proxy(false) | Disp::NotCallable => {}
            }
        }
        let desc = self.describe(&func);
        Err(self.throw_type(&format!("{desc} is not a function")))
    }

    /// As [`Vm::call`], but takes OWNERSHIP of the argument buffer. The
    /// interpreter's call ops route here so a plain JS->JS call moves its
    /// (pooled) argument vec straight into the callee frame -- the &[Value]
    /// path copies the arguments a second time in make_frame. Native/bound/
    /// proxy callees borrow the vec and recycle it; every early error simply
    /// drops it (a pool miss, never a leak).
    ///
    /// This is the interpreter's hottest call entry, so the callable check and
    /// the dispatch extraction are ONE object borrow (the layered
    /// `call_object_vec` path borrows once for `is_callable` and again for the
    /// dispatch), and the depth guard is applied here directly.
    pub(crate) fn call_valuevec(
        &mut self,
        func: Value,
        this: Value,
        args: Vec<Value>,
    ) -> Result<Value, Value> {
        enum Disp {
            Native(NativeFn),
            Bytecode(Rc<BytecodeFunction>),
            Bound(JsObject, Value, Vec<Value>),
            Proxy,
            NotCallable,
        }
        if let Value::Object(o) = &func {
            let disp = {
                let b = o.borrow();
                match &b.internal {
                    Internal::Function(FunctionInner::Native(nf)) => Disp::Native(nf.func.clone()),
                    Internal::Function(FunctionInner::Bytecode(bf)) => Disp::Bytecode(bf.clone()),
                    Internal::Function(FunctionInner::Bound(bound)) => Disp::Bound(
                        bound.target,
                        bound.bound_this.clone(),
                        bound.bound_args.clone(),
                    ),
                    Internal::Proxy(p) if p.callable => Disp::Proxy,
                    _ => Disp::NotCallable,
                }
            };
            match disp {
                Disp::NotCallable => {}
                Disp::Proxy => {
                    let o = *o;
                    let r = self.proxy_call(&o, this, &args);
                    self.recycle_value_vec(args);
                    return r;
                }
                disp => {
                    self.call_depth += 1;
                    if self.call_depth > self.max_call_depth {
                        self.call_depth -= 1;
                        return Err(self.throw_range("Maximum call stack size exceeded"));
                    }
                    // The generic call path: its caller (a native function,
                    // an interpreter helper, the embedder) may hold handles
                    // in Rust locals, so nothing it calls may collect.
                    self.gc_block += 1;
                    let r = match disp {
                        Disp::Bytecode(bf) => {
                            let o = *o;
                            self.call_bytecode_vec(&o, bf, this, args, Value::Undefined)
                        }
                        Disp::Native(f) => {
                            let r = f(self, this, &args);
                            self.recycle_value_vec(args);
                            r
                        }
                        Disp::Bound(target, bthis, bargs) => {
                            let mut all = bargs;
                            let mut args = args;
                            all.append(&mut args);
                            self.recycle_value_vec(args);
                            self.call_object_vec(&target, bthis, all, Value::Undefined)
                        }
                        Disp::Proxy | Disp::NotCallable => unreachable!(),
                    };
                    self.gc_block -= 1;
                    self.call_depth -= 1;
                    return r;
                }
            }
        }
        let desc = self.describe(&func);
        Err(self.throw_type(&format!("{desc} is not a function")))
    }

    pub(crate) fn call_object_vec(
        &mut self,
        obj: &JsObject,
        this: Value,
        args: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, Value> {
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            self.call_depth -= 1;
            return Err(self.throw_range("Maximum call stack size exceeded"));
        }
        self.gc_block += 1;
        let result = self.call_object_inner_vec(obj, this, args, new_target);
        self.gc_block -= 1;
        self.call_depth -= 1;
        result
    }

    fn call_object_inner_vec(
        &mut self,
        obj: &JsObject,
        this: Value,
        mut args: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, Value> {
        enum Disp {
            Native(NativeFn),
            Bytecode(Rc<BytecodeFunction>),
            Bound(JsObject, Value, Vec<Value>),
        }
        let disp = {
            let b = obj.borrow();
            match b.as_function() {
                Some(FunctionInner::Native(nf)) => Disp::Native(nf.func.clone()),
                Some(FunctionInner::Bytecode(bf)) => Disp::Bytecode(bf.clone()),
                Some(FunctionInner::Bound(bound)) => Disp::Bound(
                    bound.target,
                    bound.bound_this.clone(),
                    bound.bound_args.clone(),
                ),
                None => return Err(self.throw_type("not a function")),
            }
        };
        match disp {
            Disp::Native(f) => {
                let r = f(self, this, &args);
                self.recycle_value_vec(args);
                r
            }
            Disp::Bound(target, bthis, bargs) => {
                let mut all = bargs;
                all.append(&mut args);
                self.recycle_value_vec(args);
                self.call_object_vec(&target, bthis, all, new_target)
            }
            Disp::Bytecode(bf) => self.call_bytecode_vec(obj, bf, this, args, new_target),
        }
    }

    fn call_bytecode_vec(
        &mut self,
        func_obj: &JsObject,
        bf: Rc<BytecodeFunction>,
        this: Value,
        args: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, Value> {
        let kind = bf.proto.kind;
        if bf.is_class_ctor {
            return Err(self.throw_type(&format!(
                "Class constructor {} cannot be invoked without 'new'",
                bf.proto.name
            )));
        }
        if kind.is_generator() {
            let r = self.make_generator(func_obj, bf, this, &args, new_target);
            self.recycle_value_vec(args);
            return r;
        }
        // Function kernel (kernel.rs): a tiny pure-scalar body executes
        // FRAMELESS when the entry guard passes. Only plain sync functions
        // ever carry one, so this can't intercept async/generator callees.
        if bf.proto.fn_kernel.is_some() {
            if let Some(r) = self.run_fn_kernel(&bf, &args) {
                self.recycle_value_vec(args);
                return r;
            }
        }
        let uses_arguments = bf.proto.uses_arguments;
        let mut frame = match self.lean_frame(&bf, &args) {
            Some(mut frame) => {
                self.recycle_value_vec(args);
                set_value_slot(&mut frame.this, this);
                set_value_slot(&mut frame.new_target, new_target);
                frame.func = bf;
                frame
            }
            None => self.make_frame_owned(bf, this, args, new_target),
        };
        // `func_obj` has exactly one consumer — the `arguments` object's
        // `callee` — so the per-call `Rc` round-trip is skipped for the
        // overwhelming majority of functions that never materialize it.
        if uses_arguments {
            frame.func_obj = Some(*func_obj);
        }
        let token = self.trace_enter(&frame.func.proto);
        frame.trace_token = token;
        if kind.is_async() {
            Ok(self.start_async(frame))
        } else {
            match self.run_frame(frame) {
                Flow::Return(v) => {
                    self.trace_exit(token, false);
                    Ok(v)
                }
                Flow::Throw(e) => {
                    self.trace_exit(token, true);
                    Err(e)
                }
                Flow::Suspend(_) => {
                    let _ = func_obj;
                    Err(self.throw_type("internal: sync function suspended"))
                }
            }
        }
    }

    /// The interpreter call ops' fast path (see `Op::Call`): the callee was
    /// already peeked as a plain (non-generator, non-async, non-class-ctor)
    /// bytecode function sitting on the caller's operand stack under `n`
    /// arguments at `at..`. Moves the arguments straight off the caller stack
    /// into the pooled callee frame — no intermediate pooled Vec round-trip —
    /// and reuses the popped function VALUE as the callee's `func_obj` (no
    /// refcount traffic). Behavior is identical to the generic
    /// `call_valuevec` → `call_bytecode_vec` chain for this callee class.
    fn call_direct(
        &mut self,
        caller: &mut Frame,
        at: usize,
        bf: Rc<BytecodeFunction>,
        has_this: bool,
    ) -> Result<Ctl, Value> {
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            self.call_depth -= 1;
            return Err(self.throw_range("Maximum call stack size exceeded"));
        }
        // Function kernel: run frameless straight off the caller's operand
        // stack (the arguments sit at `at..`), then pop the ceremony.
        if bf.proto.fn_kernel.is_some() {
            if let Some(r) = self.run_fn_kernel(&bf, &caller.stack[at..]) {
                caller.stack.truncate(at);
                if has_this {
                    caller.stack.pop();
                }
                caller.stack.pop(); // the function value
                self.call_depth -= 1;
                caller.stack.push(r?);
                return Ok(Ctl::Next);
            }
        }
        let mut callee = self.take_frame(bf.proto.get().reg.is_some());
        callee.args.extend(caller.stack.drain(at..));
        let this = if has_this {
            caller.stack.pop().unwrap_or(Value::Undefined)
        } else {
            Value::Undefined
        };
        let func_v = caller.stack.pop().unwrap_or(Value::Undefined);
        let uses_arguments = bf.proto.uses_arguments;
        self.init_frame(&mut callee, bf, this, Value::Undefined);
        if uses_arguments {
            if let Value::Object(o) = func_v {
                callee.func_obj = Some(o);
            }
        }
        let token = self.trace_enter(&callee.func.proto);
        callee.trace_token = token;
        // The frame loop finishes the call (see `Ctl::Call`).
        Ok(Ctl::Call(callee))
    }

    /// Run `callee` to completion with `caller` parked in `gc_parked`, where
    /// the collector can trace it — the one way a running frame may call
    /// into the interpreter and still allow a collection. The caller's box
    /// is swapped for a pooled placeholder for the duration (a pointer move
    /// each way), so `caller` stays a valid frame throughout.
    #[inline]
    fn run_callee_parked(&mut self, caller: &mut Box<Frame>, callee: Box<Frame>) -> Flow {
        let placeholder = self.take_frame(true);
        let mine = std::mem::replace(caller, placeholder);
        self.gc_parked.push(mine);
        let flow = self.run_frame_gc(callee);
        let mine = self.gc_parked.pop().expect("parked caller frame");
        let placeholder = std::mem::replace(caller, mine);
        self.frame_pool.push(placeholder);
        flow
    }

    /// Verify a typed-array kernel base still resolves `.length` through the
    /// realm's canonical `%TypedArray%.prototype.length` getter: no own
    /// properties (nothing can shadow), and the FIRST `length` owner up the
    /// prototype chain is an accessor whose getter is the pinned canonical.
    /// Checked once per activation — nothing inside a kernel region can add
    /// properties or change prototypes. Any deviation declines the kernel and
    /// the generic path observes whatever the program set up.
    fn kernel_ta_len_ok(&self, o: &crate::value::JsObject) -> bool {
        let Some(canon) = &self.realm.ta_length_getter else {
            return false;
        };
        if !o.borrow().own_is_empty() {
            return false;
        }
        let key = crate::value::StrKeyRef("length");
        let mut cur = o.borrow().proto;
        // The canonical chain is 2 hops (Float64Array.prototype →
        // %TypedArray%.prototype); a longer walk is already exotic. Bound it
        // so a pathological proto chain can't turn the entry guard O(n).
        for _ in 0..4 {
            let Some(p) = cur else { break };
            let b = p.borrow();
            if let Some(prop) = b.own_get(&key) {
                return matches!(
                    &prop.kind,
                    PropertyKind::Accessor(acc)
                        if acc.get.is_some_and(|g| g.ptr_eq(canon))
                );
            }
            cur = b.proto;
        }
        false
    }

    /// Verify the global `Math` binding and each used method are still the
    /// realm's canonical objects, as plain data properties. Any deviation —
    /// deleted/replaced/shadowed `Math`, an accessor, a monkeypatched method
    /// — declines the kernel (the generic path then does whatever the
    /// program set up, observably).
    fn kernel_math_ok(&self, used: &[crate::bytecode::KMath]) -> bool {
        let Some(canon) = &self.realm.math_object else {
            return false;
        };
        {
            let g = self.realm.global.borrow();
            let math_ok = matches!(
                g.own_get(&crate::value::StrKeyRef("Math")),
                Some(PropRef {
                    kind: PropertyKind::Data { value: Value::Object(o), .. },
                    ..
                }) if o.ptr_eq(canon)
            );
            if !math_ok {
                return false;
            }
        }
        let mb = canon.borrow();
        used.iter().all(|k| {
            matches!(
                mb.own_get(&crate::value::StrKeyRef(k.name())),
                Some(PropRef {
                    kind: PropertyKind::Data { value: Value::Object(o), .. },
                    ..
                }) if o.ptr_eq(&self.realm.math_kernel[*k as usize])
            )
        })
    }

    /// Entry check for kernels containing [`KOp::ArrayPush`]/[`KOp::ArrayPop`]:
    /// the canonical Array prototype's method property must still be a plain
    /// DATA property holding the pinned canonical function (methods are
    /// writable). The receiver-side conditions (unshadowed, extensible,
    /// direct proto IS the canonical prototype) are entry-checked per
    /// receiver and re-checked per op; the element-creation chain walk is
    /// the `stores_elems` entry guard.
    fn kernel_array_method_ok(&self, name: &str, canon: &Option<JsObject>) -> bool {
        let Some(canon) = canon else {
            return false;
        };
        matches!(
            self.realm.array_proto.borrow().own_get(&crate::value::StrKeyRef(name)),
            Some(PropRef {
                kind: PropertyKind::Data { value: Value::Object(o), .. },
                ..
            }) if o.ptr_eq(canon)
        )
    }

    /// `KOp::CharCodeAt` entry guard: `String.prototype.charCodeAt` must
    /// still be a plain data property holding the canonical builtin (a
    /// patched/replaced/accessor'd method must run generically, observably).
    /// A string primitive receiver can carry no own shadow, and nothing
    /// inside a kernel can write props, so one entry check covers the
    /// activation.
    fn kernel_char_code_ok(&self) -> bool {
        let Some(canon) = &self.realm.string_char_code_at else {
            return false;
        };
        matches!(
            self.realm
                .string_proto
                .borrow()
                .own_get(&crate::value::StrKeyRef("charCodeAt")),
            Some(PropRef {
                kind: PropertyKind::Data { value: Value::Object(o), .. },
                ..
            }) if o.ptr_eq(canon)
        )
    }

    /// Execute the typed loop kernel at `Op::LoopKernel(idx)` (see
    /// `kernel.rs` for the model). Runs only when per-op accounting is off
    /// (no op budget), every mapped numeric local holds a `Number`, and every
    /// array-base local holds an object; otherwise the original header op
    /// (`Kernel::fallback`) executes and the generic interpreter takes this
    /// iteration — the kernel simply retries the next time the back-edge
    /// reaches the header. Array-element accesses re-check their fast-path
    /// conditions on every use and BAIL to the generic interpreter at the
    /// access op (operand stack reconstructed from the kernel's shape table)
    /// on any surprise — a bail is a slow iteration, never a wrong answer.
    ///
    /// `inline(never)`: called once per loop ACTIVATION (not per iteration),
    /// and keeping its large register loop out of `step` pins the codegen of
    /// both — growing this function must not perturb the interpreter's hot
    /// dispatch.
    ///
    /// The register loop is MONOMORPHIZED on whether the kernel calls pinned
    /// closures: the plain instantiation compiles the `CallKernel` arm (and
    /// the callee state's liveness) out entirely, so growing the closure
    /// tier cannot tax pure numeric/array/property loops with register
    /// spills in their dispatch.
    #[inline(never)]
    fn run_kernel_op(&mut self, frame: &mut Frame, idx: u32) -> Result<Ctl, Value> {
        let out = if frame.func.proto.kernels[idx as usize]
            .callee_slots
            .is_empty()
        {
            self.run_kernel_op_impl::<false>(frame, idx, None)?
        } else {
            self.run_kernel_op_impl::<true>(frame, idx, None)?
        };
        match out {
            KStep::Resume(ip) => Ok(Ctl::Jump(ip as usize)),
            KStep::Declined => {
                let proto = frame.func.proto.clone();
                self.step(frame, &proto.kernels[idx as usize].fallback)
            }
        }
    }

    /// Register-tier entry (`ROp::LoopKernel`): identical guard + kernel
    /// execution, but a decline is REPORTED (the reg code falls through to
    /// the translated fallback twin) and an exit/bail materializes the
    /// operand shape into the CANONICAL registers instead of the operand
    /// stack, so the register program resumes at the mapped pc.
    pub(crate) fn run_kernel_op_reg(
        &mut self,
        frame: &mut Frame,
        idx: u32,
        base: u16,
    ) -> Result<KStep, Value> {
        if frame.func.proto.kernels[idx as usize]
            .callee_slots
            .is_empty()
        {
            self.run_kernel_op_impl::<false>(frame, idx, Some(base))
        } else {
            self.run_kernel_op_impl::<true>(frame, idx, Some(base))
        }
    }

    #[inline(never)]
    fn run_kernel_op_impl<const CALLEES: bool>(
        &mut self,
        frame: &mut Frame,
        idx: u32,
        // `Some(base)` = register mode: exit shapes materialize into the
        // canonical registers starting at `num_locals + base`; `None` =
        // stack mode (shapes push onto the operand stack).
        reg_base: Option<u16>,
    ) -> Result<KStep, Value> {
        let proto = frame.func.proto.clone();
        let k = &proto.kernels[idx as usize];
        // An installed op budget makes per-op counts observable (the
        // exhaustion throw lands on an exact op); kernels would skew it.
        if self.op_budget.is_some() {
            return Ok(KStep::Declined);
        }
        // Futility latch (see the field docs): a region that keeps bailing
        // (its element/property speculation never matches the live types)
        // stops paying the guard+enter+bail cycle per iteration.
        if k.futile.get() >= KERNEL_FUTILITY_LATCH {
            {
                k.futile.set(k.futile.get().saturating_add(1));
                return Ok(KStep::Declined);
            }
        }
        for slot in k.locals.iter() {
            let ok = match slot {
                crate::bytecode::KSlot::Local(l) => {
                    matches!(frame.locals[*l as usize], Value::Number(_))
                }
                crate::bytecode::KSlot::Upvalue(u) => {
                    matches!(*frame.func.upvalues[*u as usize].borrow(), Value::Number(_))
                }
                // Function-kernel-only slot; loop translation never maps one.
                crate::bytecode::KSlot::Arg(_) => false,
            };
            if !ok {
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
        }
        for &l in k.bool_locals.iter() {
            if !matches!(frame.locals[l as usize], Value::Bool(_)) {
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
        }
        for &l in k.oslots.iter() {
            if !matches!(frame.locals[l as usize], Value::Object(_)) {
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
        }
        // Pinned STRING bases: each sslot local must hold a FLAT ASCII string
        // (unit == byte, so `StrLen`/`CharCodeAt` are O(1) and total); a
        // `charCodeAt` region additionally needs the canonical method
        // resolution. Checked before any pooled state is taken; the strings
        // themselves are cached below alongside the object bases.
        for &l in k.sslots.iter() {
            // The length cap backs the JIT's int-typed `StrLen` range
            // (`jit_ty::LEN_HI`); no allocatable string comes near it.
            let ok = matches!(
                &frame.locals[l as usize],
                Value::String(st)
                    if matches!(st.flatten_utf8(), Some(f) if f.len() == st.len_utf16()
                        && (f.len() as u64) < (1u64 << 48))
            );
            if !ok {
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
        }
        if k.uses_char_code && !self.kernel_char_code_ok() {
            {
                k.futile.set(k.futile.get().saturating_add(1));
                return Ok(KStep::Declined);
            }
        }
        // A `StoreElem` may CREATE an element (hole fill / exact append), and
        // the spec's OrdinarySet consults the prototype chain when the own
        // property is absent — so a chain carrying a reified index entry (a
        // defineProperty'd accessor / non-writable index) or an exotic proto
        // must intercept via the generic path. One entry check covers the
        // whole activation: nothing inside a kernel region can run user code
        // or restructure a property map. Read-only loops skip the walk.
        if k.stores_elems {
            for &l in k.oslots.iter() {
                if let Value::Object(o) = &frame.locals[l as usize] {
                    if !crate::value::protos_allow_any_index_create(o) {
                        {
                            k.futile.set(k.futile.get().saturating_add(1));
                            return Ok(KStep::Declined);
                        }
                    }
                }
            }
        }
        // Typed-array `.length` resolves through a prototype ACCESSOR (unlike
        // a dense array's own exotic property), so any LoadLen base holding a
        // typed array must still resolve to the canonical getter. Element
        // reads/writes need no such check — valid-index integer-indexed
        // [[Get]]/[[Set]] never consult own props or the chain, and every
        // access re-checks kind/bounds and bails otherwise.
        if k.loads_len {
            for op in k.code.iter() {
                // `LenBrCmp` is a fused `LoadLen` and needs the same check.
                let (crate::bytecode::KOp::LoadLen { obj, .. }
                | crate::bytecode::KOp::LenBrCmp { obj, .. }) = op
                else {
                    continue;
                };
                if let Value::Object(o) = &frame.locals[k.oslots[*obj as usize] as usize] {
                    if matches!(o.borrow().internal, Internal::TypedArray(_))
                        && !self.kernel_ta_len_ok(o)
                    {
                        {
                            k.futile.set(k.futile.get().saturating_add(1));
                            return Ok(KStep::Declined);
                        }
                    }
                }
            }
        }
        // Math intrinsics: the global `Math` binding must still be the
        // canonical object as a plain DATA property (an accessor or a
        // replacement would be observable), and each used method must still
        // be the canonical builtin (methods are writable). Nothing inside a
        // kernel region can mutate globals, so entry-time checks suffice.
        if !k.math_used.is_empty() && !self.kernel_math_ok(&k.math_used) {
            {
                k.futile.set(k.futile.get().saturating_add(1));
                return Ok(KStep::Declined);
            }
        }
        // Pinned `Array.prototype.push` (see `KOp::ArrayPush`): the realm
        // canonical must still back `Array.prototype.push`, and EVERY push
        // receiver must resolve `push` to it — an unshadowed (`props`
        // empty) extensible dense array whose direct proto IS the canonical
        // prototype. Checked ONCE: nothing inside a kernel region can add a
        // shadowing property or change a prototype, so the resolution holds
        // for the whole activation — which is what lets ANY mid-kernel exit
        // materialize the canonical method object into a resumed operand
        // stack (`KShapeSlot::ArrayPushFn`). A shadowed/patched/re-proto'd
        // receiver declines here and the generic loop owns it.
        if k.uses_array_push || k.uses_array_pop {
            if k.uses_array_push
                && !self.kernel_array_method_ok("push", &self.realm.array_push.clone())
            {
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
            if k.uses_array_pop
                && !self.kernel_array_method_ok("pop", &self.realm.array_pop.clone())
            {
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
            for op in k.code.iter() {
                let obj = match op {
                    KOp::ArrayPush { obj, .. } | KOp::ArrayPop { obj, .. } => *obj,
                    _ => continue,
                };
                let ok = if let Value::Object(o) = &frame.locals[k.oslots[obj as usize] as usize] {
                    let b = o.borrow();
                    matches!(b.internal, Internal::Array(_))
                        && b.own_is_empty()
                        && b.extensible
                        && b.proto
                            .as_ref()
                            .is_some_and(|p| p.ptr_eq(&self.realm.array_proto))
                } else {
                    false
                };
                if !ok {
                    {
                        k.futile.set(k.futile.get().saturating_add(1));
                        return Ok(KStep::Declined);
                    }
                }
            }
        }
        // Named-property access classes resolve ONCE per activation to raw
        // slot indices (see `KProp`) — and, since prop LOCALIZATION, to a
        // dedicated REGISTER each: the entry loads every slot's current
        // value below, the build pass rewrote the in-region accesses to
        // register Movs, and store-class registers are written back to the
        // slots on every exit/bail/interrupt unwind. Each base must be an
        // ORDINARY object whose own data property exists, holds a Number
        // (the register must carry the CURRENT value even for a store-only
        // class — a conditionally skipped store writes the original back),
        // and is writable where stored. Slots stay valid for the whole
        // activation because nothing inside a kernel region can
        // create/delete properties or run user code. Two classes resolving
        // to the SAME (object, slot) — aliased bases — would split one
        // property across two registers, so they decline.
        let mut prop_slots = std::mem::take(&mut self.kernel_prop_slots);
        prop_slots.clear();
        let mut prop_ids: Vec<(usize, u32)> = Vec::with_capacity(k.props_used.len());
        for p in k.props_used.iter() {
            let mut ok = false;
            if let Value::Object(o) = &frame.locals[k.oslots[p.oslot as usize] as usize] {
                let b = o.borrow();
                if matches!(b.internal, Internal::Ordinary) {
                    if let Some((
                        idx,
                        _,
                        PropRef {
                            kind: PropertyKind::Data { value },
                            writable,
                            ..
                        },
                    )) = b.own_get_full(&PropertyKey::str(&p.key))
                    {
                        if matches!(value, Value::Number(_)) && (!p.store || writable) {
                            let id = (o.ptr_id(), idx as u32);
                            if !prop_ids.contains(&id) {
                                prop_ids.push(id);
                                prop_slots.push(idx as u32);
                                ok = true;
                            }
                        }
                    }
                }
            }
            if !ok {
                self.kernel_prop_slots = prop_slots;
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
        }
        // Unboxed register file + array-base cache (both pooled on the Vm;
        // kernels never nest at runtime). The base objects are pinned for the
        // whole activation — sound because stores to base LOCALS inside the
        // region are rejected at translation.
        // The buffer is GROW-ONLY across activations: stale values from a
        // previous activation are unreadable by construction (every mapped
        // slot is loaded below; stack-temp registers are written before any
        // read by the virtual-stack discipline), so re-zeroing would be pure
        // memset tax.
        // Layout: the caller's window is the first KWIN slots; pinned-callee
        // windows (CALLEES) follow at fixed KWIN strides. Translation capped
        // every kernel at KWIN registers, so the dispatch loop below indexes
        // its `[f64; KWIN]` window with `& KWIN_MASK` — no bounds checks.
        let mut regs = std::mem::take(&mut self.kernel_regs);
        let need = KWIN * (1 + if CALLEES { k.callee_slots.len() } else { 0 });
        if regs.len() < need {
            regs.resize(need, 0.0);
        }
        for (r, slot) in k.locals.iter().enumerate() {
            let v = match slot {
                crate::bytecode::KSlot::Local(l) => frame.locals[*l as usize].clone(),
                crate::bytecode::KSlot::Upvalue(u) => {
                    frame.func.upvalues[*u as usize].borrow().clone()
                }
                // Function-kernel-only slot the entry guard declines. One
                // slipping through is a translator bug — nothing has executed
                // yet, so deopt to the fallback bytecode instead of aborting.
                crate::bytecode::KSlot::Arg(_) => {
                    self.kernel_regs = regs;
                    self.kernel_prop_slots = prop_slots;
                    {
                        k.futile.set(k.futile.get().saturating_add(1));
                        return Ok(KStep::Declined);
                    }
                }
            };
            if let Value::Number(n) = v {
                regs[r] = n;
            }
        }
        let bool_base = k.locals.len();
        for (j, &l) in k.bool_locals.iter().enumerate() {
            if let Value::Bool(b) = frame.locals[l as usize] {
                regs[bool_base + j] = if b { 1.0 } else { 0.0 };
            }
        }
        let mut objs = std::mem::take(&mut self.kernel_objs);
        objs.clear();
        for &l in k.oslots.iter() {
            if let Value::Object(o) = &frame.locals[l as usize] {
                objs.push(*o);
            }
        }
        // Pinned strings (validated above; immutable, so no re-checks exist).
        let mut sstrs = std::mem::take(&mut self.kernel_strs);
        sstrs.clear();
        for &l in k.sslots.iter() {
            if let Value::String(st) = &frame.locals[l as usize] {
                sstrs.push(st.clone());
            }
        }
        // Prop registers (the tail of the register file): load each resolved
        // slot's current value. The guard above proved every one a Number.
        if !k.props_used.is_empty() {
            let prop_base = k.n_regs as usize - k.props_used.len();
            for (i, p) in k.props_used.iter().enumerate() {
                let loaded = {
                    let b = objs[p.oslot as usize].borrow();
                    match b.own_get_index(prop_slots[i] as usize) {
                        Some((
                            _,
                            PropRef {
                                kind:
                                    PropertyKind::Data {
                                        value: Value::Number(n),
                                        ..
                                    },
                                ..
                            },
                        )) => Some(*n),
                        _ => None,
                    }
                };
                match loaded {
                    Some(n) => regs[prop_base + i] = n,
                    // The entry guard just resolved this slot to a Number
                    // data property; a miss is a tier bug. Nothing has
                    // executed yet — deopt to the fallback bytecode instead
                    // of aborting the process.
                    None => {
                        self.kernel_regs = regs;
                        objs.clear();
                        self.kernel_objs = objs;
                        sstrs.clear();
                        self.kernel_strs = sstrs;
                        self.kernel_prop_slots = prop_slots;
                        {
                            k.futile.set(k.futile.get().saturating_add(1));
                            return Ok(KStep::Declined);
                        }
                    }
                }
            }
        }
        // Pinned closure callees (`KOp::CallKernel`): ONE guard per
        // activation covers everything the per-call `run_fn_kernel` guard
        // would check — the callee resolution (an oslot local that in-region
        // stores reject, or a global-object own data property that nothing
        // in-region can rebind), so its identity, kernel, upvalue types and
        // the Math canonicals cannot change while the loop runs. Loop calls
        // happen at one constant depth, so a single depth check suffices; a
        // trace sink declines (it must see an enter/exit per call).
        let mut callee_bfs = std::mem::take(&mut self.kernel_callees);
        callee_bfs.clear();
        if CALLEES {
            let mut ok = self.trace_sink.is_none() && self.call_depth < self.max_call_depth;
            let mut win = KWIN;
            let mut any_uv_writes = false;
            if ok {
                for c in k.callee_slots.iter() {
                    let bf = match &c.source {
                        crate::bytecode::KCalleeSrc::Oslot(oslot) => {
                            let b = objs[*oslot as usize].borrow();
                            match &b.internal {
                                Internal::Function(FunctionInner::Bytecode(bf))
                                    if !bf.is_class_ctor =>
                                {
                                    Some(bf.clone())
                                }
                                _ => None,
                            }
                        }
                        // The `LoadGlobal` fast path: an own DATA property
                        // of the global object. Accessor / proto-inherited /
                        // missing globals decline — the generic loop then
                        // resolves (or throws the ReferenceError) exactly as
                        // the spec says.
                        crate::bytecode::KCalleeSrc::Global(name) => {
                            let g = self.realm.global.borrow();
                            match g.own_get(&PropertyKey::str(name)) {
                                Some(PropRef {
                                    kind:
                                        PropertyKind::Data {
                                            value: Value::Object(o),
                                            ..
                                        },
                                    ..
                                }) => match &o.borrow().internal {
                                    Internal::Function(FunctionInner::Bytecode(bf))
                                        if !bf.is_class_ctor =>
                                    {
                                        Some(bf.clone())
                                    }
                                    _ => None,
                                },
                                _ => None,
                            }
                        }
                    };
                    let Some(bf) = bf else {
                        ok = false;
                        break;
                    };
                    let Some(ck) = bf.proto.fn_kernel.as_ref() else {
                        ok = false;
                        break;
                    };
                    // Number-returning, non-recursive, fully-supplied args,
                    // canonical Math, Number upvalues — else stay generic.
                    // Cell-writing callees are admitted (their windows flush
                    // written cells back per call) unless a written cell
                    // aliases another of the callee's own captured cells.
                    let ck_ok = ck.rec.is_none()
                        && ck
                            .code
                            .iter()
                            .all(|op| !matches!(op, KOp::Ret { boolean: true, .. }))
                        && ck.locals.iter().all(|sl| match sl {
                            crate::bytecode::KSlot::Arg(a) => *a < u32::from(c.min_argc),
                            _ => true,
                        })
                        && (ck.math_used.is_empty() || self.kernel_math_ok(&ck.math_used))
                        && ck.locals.iter().all(|sl| match sl {
                            crate::bytecode::KSlot::Upvalue(u) => {
                                matches!(*bf.upvalues[*u as usize].borrow(), Value::Number(_))
                            }
                            _ => true,
                        })
                        && (ck.uv_writes.is_empty() || !uv_write_cells_alias(ck, &bf));
                    if !ck_ok {
                        ok = false;
                        break;
                    }
                    any_uv_writes |= !ck.uv_writes.is_empty();
                    callee_bfs.push((bf, win as u32));
                    win += KWIN;
                }
            }
            // Cross-window aliasing: a cell one callee WRITES must not be
            // captured by any other callee window (their once-per-activation
            // snapshots would go stale) or snapshot by the caller kernel's
            // own upvalue registers. Distinct bindings are distinct cells,
            // so this only fires when the same closure/cell is pinned twice.
            if ok && any_uv_writes {
                ok = !callee_cell_writes_alias(&callee_bfs, k, &frame.func.upvalues);
            }
            if !ok {
                self.kernel_regs = regs;
                objs.clear();
                self.kernel_objs = objs;
                sstrs.clear();
                self.kernel_strs = sstrs;
                self.kernel_prop_slots = prop_slots;
                callee_bfs.clear();
                self.kernel_callees = callee_bfs;
                {
                    k.futile.set(k.futile.get().saturating_add(1));
                    return Ok(KStep::Declined);
                }
            }
            // Extend the register file with the callee windows and load each
            // window's upvalue snapshot ONCE (identities are pinned; callee
            // code never writes an upvalue register). Grow-only: the buffer
            // may already be longer than this activation needs.
            if regs.len() < win {
                regs.resize(win, 0.0);
            }
            for (bf, wb) in callee_bfs.iter() {
                let ck = bf.proto.fn_kernel.as_ref().expect("guarded");
                for (r, slot) in ck.locals.iter().enumerate() {
                    if let crate::bytecode::KSlot::Upvalue(u) = slot {
                        if let Value::Number(n) = *bf.upvalues[*u as usize].borrow() {
                            regs[*wb as usize + r] = n;
                        }
                    }
                }
            }
        }
        let interrupt = self.interrupt.clone();
        let mut poll: u32 = 0;
        let mut pc = 0usize;
        // Cranelift tier (`jit` feature, `Vm::jit_enabled`): when enabled and
        // this kernel compiles (first activation; see `crate::jit` for the
        // compiled subset — including pinned-callee kernels, compiled against
        // and identity-checked per activation against the resolved callees),
        // the whole activation runs as native code between the guard above
        // and the materialization below. The native run leaves the register
        // buffer exactly as the interpreter loop would (window 0 stored
        // back; callee windows are scratch on both tiers) and reports where
        // it stopped:
        // - the index of an `Exit` op: `pc` starts there, so the loop below
        //   dispatches exactly that `Exit` and the shared write-back / shape
        //   materialization runs unchanged;
        // - `INTERRUPTED`: the same latch-and-unwind as an interpreter-tier
        //   back-edge poll hit (the `branch!` arm), written out inline here.
        // A kernel that does not compile falls through to the loop at pc 0 —
        // the tier never has a third outcome.
        #[cfg(feature = "jit")]
        if self.jit_enabled {
            // Dense direct views only for kernels that provably never
            // change any array's length or contents (no element stores,
            // no push/pop) — then a dense array's storage pointer and
            // length hold for the whole activation.
            let allow_dense = !k.stores_elems && !k.uses_array_push && !k.uses_array_pop;
            // The per-oslot element-view kinds of THIS activation: on the
            // compiling (first) activation these are baked into the code as
            // the one direct typed-array sequence per oslot; later
            // activations guard against them at run time.
            let elem_kinds: Vec<u64> = objs
                .iter()
                .map(|o| crate::jit::elem_kind_code(o, allow_dense))
                .collect();
            let native_exit =
                crate::jit::native_for_loop(k, &callee_bfs, &elem_kinds, &regs).map(|native| {
                    // Activation tables for the native run, alive exactly across
                    // it: the pinned strings (guard-validated flat ASCII), the
                    // per-oslot direct element views (numeric typed arrays of
                    // any kind; dense arrays when granted), the object cache
                    // the element shims index, and the canonical Array.prototype
                    // for the push receiver check.
                    let sstr_tab: Vec<crate::jit::SStr> = sstrs
                        .iter()
                        .map(|st| {
                            let f = st.flatten_utf8().expect("entry-guarded flat ASCII");
                            crate::jit::SStr {
                                ptr: f.as_ptr(),
                                len: f.len() as u64,
                            }
                        })
                        .collect();
                    let ta_tab: Vec<crate::jit::ElemView> = objs
                        .iter()
                        .map(|o| crate::jit::elem_view(o, allow_dense))
                        .collect();
                    let mut ctx = crate::jit::JitCtx {
                        sstr: sstr_tab.as_ptr(),
                        objs: objs.as_ptr(),
                        n_objs: objs.len() as u64,
                        ta: ta_tab.as_ptr(),
                        array_proto: if k.uses_array_push || k.uses_array_pop {
                            &self.realm.array_proto
                        } else {
                            std::ptr::null()
                        },
                        scratch: 0.0,
                        depth: 0,
                        abandon: 0,
                        poll: 0,
                        rec_uv: std::ptr::null(),
                    };
                    native.run(&mut regs, interrupt.as_deref(), &mut ctx)
                });
            match native_exit {
                None => {}
                Some(stopped_at) if stopped_at >= 0 => pc = stopped_at as usize,
                Some(_interrupted) => {
                    for (r, slot) in k.locals.iter().enumerate() {
                        if let crate::bytecode::KSlot::Local(l) = slot {
                            frame.locals[*l as usize] = Value::Number(regs[r & KWIN_MASK]);
                        }
                    }
                    for (j, &l) in k.bool_locals.iter().enumerate() {
                        frame.locals[l as usize] =
                            Value::Bool(regs[(bool_base + j) & KWIN_MASK] != 0.0);
                    }
                    writeback_kernel_props(k, &objs, &prop_slots, &regs);
                    self.kernel_regs = regs;
                    objs.clear();
                    self.kernel_objs = objs;
                    sstrs.clear();
                    self.kernel_strs = sstrs;
                    self.kernel_prop_slots = prop_slots;
                    callee_bfs.clear();
                    self.kernel_callees = callee_bfs;
                    self.op_budget = Some(0);
                    return Err(self.throw_range("execution interrupted"));
                }
            }
        }
        // Template native tier (`native` feature): run the kernel's checked
        // machine code from pc 0 over this kernel's window. It returns the
        // pc of the first op it does not implement (the loop below continues
        // there), or — every `POLL_BUDGET` taken back-edges — a poll request
        // naming the back-edge target. On an interrupt, hand over to the
        // loop with its poll counter primed so its next back-edge performs
        // the ordinary latch-and-unwind.
        #[cfg(feature = "native")]
        if self.native_enabled && pc == 0 {
            if let Some(unit) = k.tmpl.get(&k.code) {
                let mut entry = 0u32;
                loop {
                    let r = unit.run(&mut regs[..KWIN], entry, crate::native::POLL_BUDGET);
                    if r & crate::native::POLL == 0 {
                        pc = r as usize;
                        break;
                    }
                    entry = r & !crate::native::POLL;
                    if interrupt
                        .as_ref()
                        .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        pc = entry as usize;
                        poll = 0xFF;
                        break;
                    }
                }
            }
        }
        // Masked fixed window: `w` is this kernel's window (first KWIN slots);
        // `wtail` holds the pinned-callee windows at KWIN strides (CALLEES
        // only). Every register index is `< n_regs ≤ KWIN` by translation, so
        // `& KWIN_MASK` is an identity on valid indices that proves the access
        // in-bounds — the dispatch loop below carries no bounds checks.
        let (whead, wtail) = regs.split_at_mut(KWIN);
        let w: &mut [f64; KWIN] = whead.try_into().expect("sized above");
        let code = &k.code;
        let (resume_ip, shape) = loop {
            // Latch-and-unwind for ops the translator promised this loop
            // never contains — a TIER BUG, but one that must stay inside the
            // sandbox: write the (valid, Number/Bool) register state back,
            // restore the pooled buffers, and throw a catchable internal
            // error instead of aborting the host process.
            macro_rules! kernel_internal_error {
                ($msg:expr) => {{
                    for (r, slot) in k.locals.iter().enumerate() {
                        if let crate::bytecode::KSlot::Local(l) = slot {
                            frame.locals[*l as usize] = Value::Number(w[r & KWIN_MASK]);
                        }
                    }
                    for (j, &l) in k.bool_locals.iter().enumerate() {
                        frame.locals[l as usize] =
                            Value::Bool(w[(bool_base + j) & KWIN_MASK] != 0.0);
                    }
                    writeback_kernel_props(k, &objs, &prop_slots, &w[..]);
                    self.kernel_regs = regs;
                    objs.clear();
                    self.kernel_objs = objs;
                    sstrs.clear();
                    self.kernel_strs = sstrs;
                    self.kernel_prop_slots = prop_slots;
                    callee_bfs.clear();
                    self.kernel_callees = callee_bfs;
                    return Err(self.throw_internal($msg));
                }};
            }
            // Taken branches funnel through here so back-edges can poll the
            // cooperative interrupt flag at the interpreter's cadence.
            macro_rules! branch {
                ($t:expr) => {{
                    let t = $t as usize;
                    if t <= pc {
                        poll = poll.wrapping_add(1);
                        if poll & 0xFF == 0 {
                            if let Some(flag) = &interrupt {
                                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                                    // Same latch-and-unwind as the interpreter
                                    // loop: zero the budget so a JS catch
                                    // cannot resume execution.
                                    for (r, slot) in k.locals.iter().enumerate() {
                                        if let crate::bytecode::KSlot::Local(l) = slot {
                                            frame.locals[*l as usize] =
                                                Value::Number(w[r & KWIN_MASK]);
                                        }
                                    }
                                    for (j, &l) in k.bool_locals.iter().enumerate() {
                                        frame.locals[l as usize] =
                                            Value::Bool(w[(bool_base + j) & KWIN_MASK] != 0.0);
                                    }
                                    writeback_kernel_props(k, &objs, &prop_slots, &w[..]);
                                    self.kernel_regs = regs;
                                    objs.clear();
                                    self.kernel_objs = objs;
                                    sstrs.clear();
                                    self.kernel_strs = sstrs;
                                    self.kernel_prop_slots = prop_slots;
                                    callee_bfs.clear();
                                    self.kernel_callees = callee_bfs;
                                    self.op_budget = Some(0);
                                    return Err(self.throw_range("execution interrupted"));
                                }
                            }
                        }
                    }
                    pc = t;
                    continue;
                }};
            }
            match code[pc] {
                KOp::Mov { dst, src } => w[dst as usize & KWIN_MASK] = w[src as usize & KWIN_MASK],
                KOp::Const { dst, k } => w[dst as usize & KWIN_MASK] = k,
                KOp::Add { dst, a, b } => {
                    w[dst as usize & KWIN_MASK] =
                        w[a as usize & KWIN_MASK] + w[b as usize & KWIN_MASK]
                }
                KOp::AddK { dst, a, k } => {
                    w[dst as usize & KWIN_MASK] = w[a as usize & KWIN_MASK] + k
                }
                KOp::Arith { kind, dst, a, b } => {
                    w[dst as usize & KWIN_MASK] =
                        number_arith_raw(w[a as usize & KWIN_MASK], w[b as usize & KWIN_MASK], kind)
                }
                KOp::ArithK { kind, dst, a, k } => {
                    w[dst as usize & KWIN_MASK] =
                        number_arith_raw(w[a as usize & KWIN_MASK], k, kind)
                }
                KOp::Neg { dst, src } => w[dst as usize & KWIN_MASK] = -w[src as usize & KWIN_MASK],
                KOp::BitNot { dst, src } => {
                    w[dst as usize & KWIN_MASK] =
                        !crate::vm::to_int32(w[src as usize & KWIN_MASK]) as f64
                }
                KOp::Br { target } => branch!(target),
                KOp::BrCmp {
                    cmp,
                    a,
                    b,
                    if_true,
                    target,
                } => {
                    if knum_cmp(cmp, w[a as usize & KWIN_MASK], w[b as usize & KWIN_MASK])
                        == if_true
                    {
                        branch!(target)
                    }
                }
                KOp::BrCmpK {
                    cmp,
                    a,
                    k,
                    if_true,
                    target,
                } => {
                    if knum_cmp(cmp, w[a as usize & KWIN_MASK], k) == if_true {
                        branch!(target)
                    }
                }
                KOp::BrFalsy { src, target } => {
                    if !knum_truthy(w[src as usize & KWIN_MASK]) {
                        branch!(target)
                    }
                }
                KOp::BrTruthy { src, target } => {
                    if knum_truthy(w[src as usize & KWIN_MASK]) {
                        branch!(target)
                    }
                }
                // Dense element read: full fast-path re-check (shared core,
                // see [`kernel_elem_load`]), else bail to the generic op
                // (the `bail` target is an Exit stub).
                KOp::LoadElem {
                    dst,
                    obj,
                    idx,
                    bail,
                } => match kernel_elem_load(&objs, obj as usize, w[idx as usize & KWIN_MASK]) {
                    Some(n) => w[dst as usize & KWIN_MASK] = n,
                    None => branch!(bail),
                },
                // Pinned-native push: append + new length, in-kernel. The
                // entry guard proved the canonical method still resolves
                // and (stores_elems) that no proto can intercept element
                // creation; the receiver conditions re-check per push —
                // anything else re-runs the whole generic Call via the
                // bail (the method object reconstructed from the realm).
                KOp::ArrayPush {
                    obj,
                    val,
                    dst,
                    bail,
                } => match kernel_array_push(
                    &objs,
                    obj as usize,
                    &self.realm.array_proto,
                    w[val as usize & KWIN_MASK],
                ) {
                    Some(len) => w[dst as usize & KWIN_MASK] = len,
                    None => branch!(bail),
                },
                // Pinned-native pop: remove + yield the last element when it
                // is a plain Number. An empty array (undefined result), a
                // trailing hole (prototype consult), or a non-Number element
                // re-runs the generic Call via the bail.
                KOp::ArrayPop { obj, dst, bail } => match kernel_array_pop(&objs, obj as usize) {
                    Some(n) => w[dst as usize & KWIN_MASK] = n,
                    None => branch!(bail),
                },
                // Dense element write: in-place overwrite (exactly the
                // `Op::SetPropDynamic` fast-path conditions), an in-bounds
                // HOLE fill, or an exact one-past-the-end APPEND. Filling and
                // appending CREATE a property, so they additionally require
                // the array to be extensible (a sealed/prevented receiver
                // must reject through the generic path: silent in sloppy,
                // TypeError in strict) and to stay under the dense-storage
                // bound (the generic path owns that RangeError). Everything
                // else bails.
                KOp::StoreElem {
                    obj,
                    idx,
                    val,
                    bail,
                } => {
                    let ok = kernel_elem_store(
                        &objs,
                        obj as usize,
                        w[idx as usize & KWIN_MASK],
                        w[val as usize & KWIN_MASK],
                    );
                    if !ok {
                        branch!(bail)
                    }
                }
                KOp::CmpSet { cmp, dst, a, b } => {
                    w[dst as usize & KWIN_MASK] =
                        if knum_cmp(cmp, w[a as usize & KWIN_MASK], w[b as usize & KWIN_MASK]) {
                            1.0
                        } else {
                            0.0
                        }
                }
                KOp::BoolNot { dst, src } => {
                    w[dst as usize & KWIN_MASK] = if knum_truthy(w[src as usize & KWIN_MASK]) {
                        0.0
                    } else {
                        1.0
                    }
                }
                KOp::Math1 { kind, dst, src } => {
                    w[dst as usize & KWIN_MASK] = kmath1(kind, w[src as usize & KWIN_MASK])
                }
                KOp::Math2 { kind, dst, a, b } => {
                    w[dst as usize & KWIN_MASK] =
                        kmath2(kind, w[a as usize & KWIN_MASK], w[b as usize & KWIN_MASK])
                }
                // Dense array `length` (unshadowed only) or typed-array
                // effective length (the entry guard verified the canonical
                // accessor resolution for typed-array bases; the length
                // itself cannot change mid-activation — resize/detach require
                // calls, which kernel regions exclude), else bail.
                KOp::LoadLen { dst, obj, bail } => match kernel_elem_len(&objs, obj as usize) {
                    Some(len) => w[dst as usize & KWIN_MASK] = len,
                    None => branch!(bail),
                },
                // Prop LOCALIZATION rewrote every LoadProp/StoreProp into a
                // register Mov at kernel build; the slots live only in the
                // entry load and the exit/unwind write-back now.
                KOp::LoadProp { .. } | KOp::StoreProp { .. } => {
                    kernel_internal_error!("prop op survived kernel build")
                }
                KOp::Mov2 { d1, s1, d2, s2 } => {
                    w[d1 as usize & KWIN_MASK] = w[s1 as usize & KWIN_MASK];
                    w[d2 as usize & KWIN_MASK] = w[s2 as usize & KWIN_MASK];
                    // The unfused second op remains in the next slot as a
                    // branch-target landing pad; skip it.
                    pc += 1;
                }
                KOp::ArithAdd {
                    kind,
                    dst,
                    a,
                    b,
                    d2,
                    a2,
                    b2,
                } => {
                    w[dst as usize & KWIN_MASK] = number_arith_raw(
                        w[a as usize & KWIN_MASK],
                        w[b as usize & KWIN_MASK],
                        kind,
                    );
                    w[d2 as usize & KWIN_MASK] =
                        w[a2 as usize & KWIN_MASK] + w[b2 as usize & KWIN_MASK];
                    pc += 1;
                }
                KOp::AddKBr { dst, a, k, target } => {
                    w[dst as usize & KWIN_MASK] = w[a as usize & KWIN_MASK] + k;
                    branch!(target)
                }
                KOp::ArithKAdd {
                    kind,
                    dst,
                    a,
                    k,
                    d2,
                    a2,
                    b2,
                } => {
                    w[dst as usize & KWIN_MASK] =
                        number_arith_raw(w[a as usize & KWIN_MASK], k, kind);
                    w[d2 as usize & KWIN_MASK] =
                        w[a2 as usize & KWIN_MASK] + w[b2 as usize & KWIN_MASK];
                    pc += 1;
                }
                // Fused `i < a.length` header test: LoadLen's semantics (and
                // bail edge) then BrCmp's compare-and-branch, one dispatch.
                KOp::LenBrCmp {
                    dst,
                    obj,
                    bail,
                    cmp,
                    a,
                    b,
                    if_true,
                    target,
                } => {
                    match kernel_elem_len(&objs, obj as usize) {
                        Some(len) => w[dst as usize & KWIN_MASK] = len,
                        None => branch!(bail),
                    }
                    if knum_cmp(cmp, w[a as usize & KWIN_MASK], w[b as usize & KWIN_MASK])
                        == if_true
                    {
                        branch!(target)
                    }
                    pc += 1;
                }
                // Fused `s += a[i]`: LoadElem's semantics (and bail edge)
                // then the accumulating Add, one dispatch.
                KOp::LoadElemAdd {
                    dst,
                    obj,
                    idx,
                    bail,
                    d2,
                    a2,
                    b2,
                } => {
                    match kernel_elem_load(&objs, obj as usize, w[idx as usize & KWIN_MASK]) {
                        Some(n) => w[dst as usize & KWIN_MASK] = n,
                        None => branch!(bail),
                    }
                    w[d2 as usize & KWIN_MASK] =
                        w[a2 as usize & KWIN_MASK] + w[b2 as usize & KWIN_MASK];
                    pc += 1;
                }
                // Fused `a[i] <op> …` (the dot-product second load feeding
                // its multiply): LoadElem then Arith, one dispatch.
                KOp::LoadElemArith {
                    dst,
                    obj,
                    idx,
                    bail,
                    kind,
                    d2,
                    a2,
                    b2,
                } => {
                    match kernel_elem_load(&objs, obj as usize, w[idx as usize & KWIN_MASK]) {
                        Some(n) => w[dst as usize & KWIN_MASK] = n,
                        None => branch!(bail),
                    }
                    w[d2 as usize & KWIN_MASK] = number_arith_raw(
                        w[a2 as usize & KWIN_MASK],
                        w[b2 as usize & KWIN_MASK],
                        kind,
                    );
                    pc += 1;
                }
                // Pinned-string reads: TOTAL on the entry-guarded flat-ASCII
                // string (unit == byte). `StrLen` is an activation constant;
                // `CharCodeAt` computes ToIntegerOrInfinity (NaN→0, truncate
                // toward zero, saturating casts) and the out-of-range NaN
                // exactly — no bail exists.
                KOp::StrLen { dst, str } => {
                    w[dst as usize & KWIN_MASK] = sstrs[str as usize].len_utf16() as f64;
                }
                KOp::CharCodeAt { dst, str, idx, .. } => {
                    let i = w[idx as usize & KWIN_MASK];
                    let bytes = sstrs[str as usize]
                        .flatten_utf8()
                        .expect("entry-guarded flat ASCII")
                        .as_bytes();
                    let p = if i.is_nan() { 0i64 } else { i as i64 };
                    w[dst as usize & KWIN_MASK] =
                        match usize::try_from(p).ok().and_then(|p| bytes.get(p)) {
                            Some(&b) => b as f64,
                            None => f64::NAN,
                        };
                }
                // A pinned-closure call: copy the arguments into the
                // callee's window and run its (guarded) kernel inline.
                KOp::CallKernel {
                    dst,
                    fslot,
                    base,
                    argc: _,
                } if CALLEES => {
                    let (bf, wb) = &callee_bfs[fslot as usize];
                    let ck = bf.proto.fn_kernel.as_ref().expect("guarded");
                    // Callee windows live in `wtail` at KWIN strides (window
                    // base `wb` counts from the buffer start, so subtract the
                    // caller's window).
                    let cw: &mut [f64; KWIN] = (&mut wtail[*wb as usize - KWIN..][..KWIN])
                        .try_into()
                        .expect("sized above");
                    for (r, slot) in ck.locals.iter().enumerate() {
                        if let crate::bytecode::KSlot::Arg(a) = slot {
                            cw[r & KWIN_MASK] = w[(base as usize + *a as usize) & KWIN_MASK];
                        }
                    }
                    let ret = run_callee_window(cw, ck, &interrupt, &mut poll);
                    // A cell-writing callee flushes after EVERY call (return
                    // or interrupt): the cell must be current before any
                    // subsequent op that can bail to the generic loop, whose
                    // remaining iterations call the callee generically. The
                    // register persists in the pinned window, so no reload
                    // is needed — nothing else can write the cell mid-loop
                    // (cross-window aliasing declined at entry).
                    if !ck.uv_writes.is_empty() {
                        flush_uv_writes(ck, bf, cw);
                    }
                    match ret {
                        CalleeOut::Ret(ret) => {
                            w[dst as usize & KWIN_MASK] = ret;
                        }
                        CalleeOut::BadOp => {
                            kernel_internal_error!("unsupported op in a callee kernel")
                        }
                        CalleeOut::Interrupted => {
                            // Interrupted on a callee back-edge: the same
                            // latch-and-unwind as an interrupted caller edge.
                            for (r, slot) in k.locals.iter().enumerate() {
                                if let crate::bytecode::KSlot::Local(l) = slot {
                                    frame.locals[*l as usize] = Value::Number(w[r & KWIN_MASK]);
                                }
                            }
                            for (j, &l) in k.bool_locals.iter().enumerate() {
                                frame.locals[l as usize] =
                                    Value::Bool(w[(bool_base + j) & KWIN_MASK] != 0.0);
                            }
                            writeback_kernel_props(k, &objs, &prop_slots, &w[..]);
                            self.kernel_regs = regs;
                            objs.clear();
                            self.kernel_objs = objs;
                            sstrs.clear();
                            self.kernel_strs = sstrs;
                            self.kernel_prop_slots = prop_slots;
                            callee_bfs.clear();
                            self.kernel_callees = callee_bfs;
                            self.op_budget = Some(0);
                            return Err(self.throw_range("execution interrupted"));
                        }
                    }
                }
                KOp::Exit { resume_ip, shape } => break (resume_ip, shape),
                // Plain instantiation: a kernel without callee_slots never
                // contains CallKernel (translator invariant).
                KOp::CallKernel { .. } => {
                    kernel_internal_error!("CallKernel in a plain kernel loop")
                }
                // Function-kernel-only ops; loop translation never emits them.
                KOp::Ret { .. } | KOp::SelfCall { .. } => {
                    kernel_internal_error!("fn op in a loop kernel")
                }
            }
            pc += 1;
        };
        // Materialize: every mapped numeric local back to the frame (as
        // Numbers), then the operand stack from the exit's shape (bottom-up:
        // registers as Numbers, object slots as objects), then resume the
        // bytecode interpreter at the exit's target.
        for (r, slot) in k.locals.iter().enumerate() {
            if let crate::bytecode::KSlot::Local(l) = slot {
                frame.locals[*l as usize] = Value::Number(w[r & KWIN_MASK]);
            }
        }
        for (j, &l) in k.bool_locals.iter().enumerate() {
            frame.locals[l as usize] = Value::Bool(w[(bool_base + j) & KWIN_MASK] != 0.0);
        }
        writeback_kernel_props(k, &objs, &prop_slots, &w[..]);
        if k.shapes[shape as usize].is_empty() {
            // Clean statement-boundary exit: healthy kernel; decay.
            k.futile.set(k.futile.get().saturating_sub(1));
        } else {
            // Mid-expression bail: speculation missed; bump toward the latch.
            k.futile.set(k.futile.get().saturating_add(1));
        }
        // Register mode resumes the register program at the mapped pc: the
        // operand shape lands in the CANONICAL registers (`canon(d) =
        // num_locals + d`) — the exact slots the seeded label state at the
        // resume ip reads them from. Stack mode pushes the operand stack.
        let canon_base = proto.num_locals as usize + reg_base.unwrap_or(0) as usize;
        for (d, slot) in k.shapes[shape as usize].iter().enumerate() {
            let v = match slot {
                crate::bytecode::KShapeSlot::Num(r) => Value::Number(w[*r as usize & KWIN_MASK]),
                crate::bytecode::KShapeSlot::Bool(r) => {
                    Value::Bool(w[*r as usize & KWIN_MASK] != 0.0)
                }
                crate::bytecode::KShapeSlot::Obj(o) => Value::Object(objs[*o as usize]),
                // The guard proved the live values ARE the canonicals.
                crate::bytecode::KShapeSlot::MathObj => {
                    Value::Object(self.realm.math_object.expect("guarded"))
                }
                crate::bytecode::KShapeSlot::MathFn(kind) => {
                    Value::Object(self.realm.math_kernel[*kind as usize])
                }
                crate::bytecode::KShapeSlot::ArrayPushFn => {
                    Value::Object(self.realm.array_push.expect("guarded"))
                }
                crate::bytecode::KShapeSlot::ArrayPopFn => {
                    Value::Object(self.realm.array_pop.expect("guarded"))
                }
                crate::bytecode::KShapeSlot::Str(sl) => Value::String(sstrs[*sl as usize].clone()),
                crate::bytecode::KShapeSlot::CharCodeFn => {
                    Value::Object(self.realm.string_char_code_at.expect("guarded"))
                }
            };
            if reg_base.is_some() {
                frame.locals[canon_base + d] = v;
            } else {
                frame.stack.push(v);
            }
        }
        self.kernel_regs = regs;
        objs.clear();
        self.kernel_objs = objs;
        sstrs.clear();
        self.kernel_strs = sstrs;
        self.kernel_prop_slots = prop_slots;
        callee_bfs.clear();
        self.kernel_callees = callee_bfs;
        Ok(KStep::Resume(resume_ip))
    }

    /// Execute a FUNCTION kernel (`FuncProto::fn_kernel`): the entire call
    /// runs in unboxed registers with no frame at all. `None` = the entry
    /// guard declined (an op budget installed — per-op counts are observable;
    /// a trace sink active — it must see an enter/exit per call; a consumed
    /// argument or captured upvalue not a `Number`; a monkeypatched `Math`;
    /// a written cell aliasing another captured cell) — the caller proceeds
    /// down the ordinary frame path. Cells the body writes (`uv_writes`)
    /// buffer in registers and flush back on completion. `Some` is the call's
    /// exact result, bit-identical to the generic path by the loop-kernel
    /// argument (shared numeric cores, an op set closed over numbers, typed
    /// returns). Callers have already applied the depth guard, so the
    /// max-call-depth RangeError fires identically on both paths.
    fn run_fn_kernel(
        &mut self,
        bf: &Rc<BytecodeFunction>,
        args: &[Value],
    ) -> Option<Result<Value, Value>> {
        let k = bf.proto.fn_kernel.as_ref()?;
        if self.op_budget.is_some() || self.trace_sink.is_some() {
            return None;
        }
        // Recursive kernels (self or mutual) run the windowed executor.
        if k.rec.is_some() {
            return self.run_fn_kernel_rec(bf, args);
        }
        // One fixed window on the native stack (function kernels are tiny and
        // never nest at runtime); masked indexing inside the executor makes
        // every register access bounds-check-free.
        let mut regs = [0.0f64; KWIN];
        for (r, slot) in k.locals.iter().enumerate() {
            match slot {
                crate::bytecode::KSlot::Arg(a) => match args.get(*a as usize) {
                    Some(Value::Number(n)) => regs[r & KWIN_MASK] = *n,
                    _ => return None,
                },
                // Internal locals are pure register scratch: translation
                // proved a store dominates every read, so no frame slot is
                // needed (and none exists).
                crate::bytecode::KSlot::Local(_) => {}
                crate::bytecode::KSlot::Upvalue(u) => match &*bf.upvalues[*u as usize].borrow() {
                    Value::Number(n) => regs[r & KWIN_MASK] = *n,
                    _ => return None,
                },
            }
        }
        if !k.math_used.is_empty() && !self.kernel_math_ok(&k.math_used) {
            return None;
        }
        // Written cells (`uv_writes`) buffer in their registers and flush on
        // completion (out-of-line: most kernels have no writes, and keeping
        // this function small protects the LTO inlining of the hot paths).
        if !k.uv_writes.is_empty() && uv_write_cells_alias(k, bf) {
            return None;
        }
        // Cranelift tier (`jit` feature, `Vm::jit_enabled`): identical
        // contract to the loop-kernel seam in `run_kernel_op_impl` — the
        // native run leaves `regs` exactly as `exec_fn_kernel_code` would,
        // stopping at a `Ret` (whose typed result is constructed from the
        // same register the interpreter would read) or on an interrupt
        // (handled exactly like `FnKernelOut::Interrupted`). A kernel that
        // does not compile falls through to the interpreter unchanged.
        #[cfg(feature = "jit")]
        if self.jit_enabled {
            if let Some(stopped_at) = crate::jit::maybe_run(k, &mut regs, self.interrupt.as_deref())
            {
                if stopped_at >= 0 {
                    let KOp::Ret { src, boolean } = k.code[stopped_at as usize] else {
                        // Tier bug (the native program can only stop at an op
                        // it compiled as a terminator, and fn-mode translation
                        // emits no `Exit`). The kernel is pure and nothing was
                        // flushed, so declining to the generic call path
                        // re-runs the function with correct semantics —
                        // `FnKernelOut::BadOp`'s exact handling.
                        return None;
                    };
                    if !k.uv_writes.is_empty() {
                        flush_uv_writes(k, bf, &regs);
                    }
                    return Some(Ok(if boolean {
                        Value::Bool(regs[src as usize & KWIN_MASK] != 0.0)
                    } else {
                        Value::Number(regs[src as usize & KWIN_MASK])
                    }));
                }
                // Interrupted on a native back-edge poll.
                if !k.uv_writes.is_empty() {
                    flush_uv_writes(k, bf, &regs);
                }
                self.op_budget = Some(0);
                return Some(Err(self.throw_range("execution interrupted")));
            }
        }
        let interrupt = self.interrupt.clone();
        let mut poll: u32 = 0;
        match exec_fn_kernel_code(&k.code, &mut regs, &interrupt, &mut poll) {
            FnKernelOut::Ret(ret) => {
                if !k.uv_writes.is_empty() {
                    flush_uv_writes(k, bf, &regs);
                }
                Some(Ok(ret))
            }
            FnKernelOut::Interrupted => {
                if !k.uv_writes.is_empty() {
                    flush_uv_writes(k, bf, &regs);
                }
                // Interrupted on a back-edge: latch the zero budget so a JS
                // catch cannot resume execution.
                self.op_budget = Some(0);
                Some(Err(self.throw_range("execution interrupted")))
            }
            // Tier bug (an op fn-mode translation never emits). The kernel is
            // pure and nothing was flushed, so declining to the generic call
            // path re-runs the function with correct semantics.
            FnKernelOut::BadOp => None,
        }
    }

    /// The WINDOWED executor for RECURSIVE function kernels
    /// ([`Kernel::rec`]): each [`KOp::SelfCall`] pushes a fresh register
    /// window and an explicit (caller, return-pc, dst, caller-window) record
    /// — the whole recursion (self OR mutual) runs without a single frame or
    /// `Value`. Entry resolves the recursion FAMILY once:
    ///
    /// - Every [`SelfRefKind`] must hold for its member — a `Global` name
    ///   must be a plain data property holding that very closure — and every
    ///   UPVALUE callee cell must hold the member it resolved to (pointer
    ///   identity; self for a self-capture, the partner for function-scoped
    ///   mutual recursion), so a shadowed/rebound/accessor'd reference
    ///   declines to the generic path.
    /// - Each [`KernelRec::globals`] name must resolve to a plain sync
    ///   bytecode closure carrying a function kernel, transitively closed
    ///   over the whole family (bounded), with every member's `Ret` type
    ///   matching the entry kernel's and every call site supplying at least
    ///   the resolved callee's consumed arguments.
    ///
    /// Nothing inside a RECURSIVE kernel can write globals or cells
    /// (upvalue-writing kernels decline this tier at translation and at
    /// family resolution), so the entry resolution holds for the whole
    /// activation. Depth mirrors the
    /// interpreter's limit; on overflow the activation is ABANDONED and
    /// `None` returned — sound because kernels are pure (registers only),
    /// and the caller's generic rerun then raises the spec RangeError from
    /// the exact frame it belongs to.
    ///
    /// The resolved family is CACHED ([`RecFamily`], keyed by the entry
    /// closure's identity): resolution allocates half a dozen tables and
    /// walks every member's code, which dominated shallow recursions
    /// (isEven-class) when paid per outer call. A hit re-verifies only the
    /// dynamic facts — recorded global slots (key-verified, no hashing),
    /// upvalue self-cells, canonical `Math` — and re-snapshots upvalue
    /// values; any failure drops the entry and re-resolves from scratch,
    /// which is exactly the uncached behavior. Hit or miss is therefore
    /// unobservable: same declines, same results.
    fn run_fn_kernel_rec(
        &mut self,
        bf: &Rc<BytecodeFunction>,
        args: &[Value],
    ) -> Option<Result<Value, Value>> {
        let k0 = bf.proto.fn_kernel.as_ref()?;
        k0.rec.as_deref()?;

        #[cfg_attr(not(feature = "jit"), expect(unused_mut))]
        let mut fam = match self.take_rec_family(bf) {
            Some(f) => f,
            None => self.build_rec_family(bf)?,
        };
        let ret_bool = fam.ret_bool;

        // --- Window 0: the invoked member's arguments and upvalues. Windows
        // are FIXED KWIN-slot strides (window d = regs[d*KWIN..(d+1)*KWIN]),
        // so the dispatch loop below runs over a `&mut [f64; KWIN]` with
        // masked, bounds-check-free indexing. The buffer is GROW-ONLY across
        // activations: a deep recursion leaves it at its high-water length,
        // so the next outer call's window pushes (`SelfCall`'s conditional
        // resize) stop paying a zero-fill per window — which was ~11% of the
        // mutual-recursion workload. Stale values are unreadable:
        // args/upvalues are written here, locals are store-before-read by
        // translation proof.
        let mut regs = std::mem::take(&mut self.kernel_regs);
        if regs.len() < KWIN {
            regs.resize(KWIN, 0.0);
        }
        for &(r, a) in &fam.arg_slots[0] {
            match args.get(a) {
                Some(Value::Number(v)) => regs[r] = *v,
                _ => {
                    self.kernel_regs = regs;
                    self.park_rec_family(fam);
                    return None;
                }
            }
        }
        for &(r, _, v) in &fam.uv_snaps[0] {
            regs[r] = v;
        }

        // Cranelift tier (`jit` feature, `Vm::jit_enabled`): the RESOLVED
        // family compiles to one native function per member, mutually
        // calling each other directly (`crate::jit::compile_family`).
        // Everything the windowed executor establishes still holds: the
        // resolution above verified every self-reference and callee cell,
        // window 0 is loaded with the guarded arguments, upvalue snapshots
        // travel through the family's flattened table, and the native code
        // mirrors the executor's exact per-call depth guard (abandoning
        // into the generic rerun, which raises the spec RangeError) and
        // interrupt-poll placement.
        #[cfg(feature = "jit")]
        if self.jit_enabled {
            // Resolve-and-cache: the compiled code travels WITH the family
            // through the park/take cache (it was compiled against exactly
            // these members and this callee map), so a cache hit skips the
            // per-call identity re-checks.
            if fam.native.is_none() {
                fam.native = crate::jit::native_for_family(k0, &fam);
            }
            if let Some(native) = fam.native.clone() {
                let mut jctx = crate::jit::JitCtx::empty();
                jctx.depth = self.max_call_depth.saturating_sub(self.call_depth) as i64;
                jctx.rec_uv = fam.uv_flat.as_ptr();
                let code = native.run(&mut regs, self.interrupt.as_deref(), &mut jctx);
                let raw = jctx.scratch;
                self.kernel_regs = regs;
                self.park_rec_family(fam);
                return match code {
                    c if c >= 0 => Some(Ok(if ret_bool {
                        Value::Bool(raw != 0.0)
                    } else {
                        Value::Number(raw)
                    })),
                    crate::jit::INTERRUPTED => {
                        self.op_budget = Some(0);
                        Some(Err(self.throw_range("execution interrupted")))
                    }
                    // REC_ABANDONED: the depth budget ran out — the pure
                    // activation is discarded and the generic rerun owns
                    // the spec RangeError.
                    _ => None,
                };
            }
        }

        /// How the windowed loop below exited; the single tail then parks
        /// the pooled buffers + family exactly once on every path.
        enum RecOut {
            Done(Value),
            Interrupted,
            Abandon,
        }
        /// A window-crossing step the masked dispatch loop cannot perform
        /// while it holds the current window borrow: perform it over the
        /// full buffer, then re-enter with the new window.
        enum Act {
            Call { t: usize, abase: u16, dst: u16 },
            Ret { v: f64 },
        }

        let interrupt = self.interrupt.clone();
        let mut poll: u32 = 0;
        // (caller member, return pc, dst register, caller window base) —
        // pooled on the Vm so a deep recursion allocates its stack once per
        // Vm, not once per outer call.
        let mut calls = std::mem::take(&mut self.rec_calls);
        debug_assert!(calls.is_empty());
        let mut cur = 0usize;
        let mut base = 0usize;
        let mut pc = 0usize;
        let out = 'outer: loop {
            // Member level: table hoists happen only when the executing
            // MEMBER changes; same-kernel calls/returns (fib-class, the
            // overwhelming case) stay inside the window loop below.
            let code: &[KOp] = &fam.funcs[cur]
                .proto
                .fn_kernel
                .as_ref()
                .expect("resolved family")
                .code;
            let cur_map = &fam.callee_map[cur][..];
            'win: loop {
                // The current activation's fixed window (strided, sized above).
                let w: &mut [f64; KWIN] = (&mut regs[base..base + KWIN])
                    .try_into()
                    .expect("strided window");
                let act = loop {
                    macro_rules! poll_interrupt {
                        () => {{
                            poll = poll.wrapping_add(1);
                            if poll & 0xFF == 0 {
                                if let Some(flag) = &interrupt {
                                    if flag.load(std::sync::atomic::Ordering::Relaxed) {
                                        break 'outer RecOut::Interrupted;
                                    }
                                }
                            }
                        }};
                    }
                    macro_rules! branch {
                        ($t:expr) => {{
                            let t = $t as usize;
                            if t <= pc {
                                poll_interrupt!();
                            }
                            pc = t;
                            continue;
                        }};
                    }
                    match code[pc] {
                        KOp::Mov { dst, src } => {
                            w[dst as usize & KWIN_MASK] = w[src as usize & KWIN_MASK]
                        }
                        KOp::Const { dst, k } => w[dst as usize & KWIN_MASK] = k,
                        KOp::Add { dst, a, b } => {
                            w[dst as usize & KWIN_MASK] =
                                w[a as usize & KWIN_MASK] + w[b as usize & KWIN_MASK]
                        }
                        KOp::AddK { dst, a, k } => {
                            w[dst as usize & KWIN_MASK] = w[a as usize & KWIN_MASK] + k
                        }
                        KOp::Arith { kind, dst, a, b } => {
                            w[dst as usize & KWIN_MASK] = number_arith_raw(
                                w[a as usize & KWIN_MASK],
                                w[b as usize & KWIN_MASK],
                                kind,
                            )
                        }
                        KOp::ArithK { kind, dst, a, k } => {
                            w[dst as usize & KWIN_MASK] =
                                number_arith_raw(w[a as usize & KWIN_MASK], k, kind)
                        }
                        KOp::Neg { dst, src } => {
                            w[dst as usize & KWIN_MASK] = -w[src as usize & KWIN_MASK]
                        }
                        KOp::BitNot { dst, src } => {
                            w[dst as usize & KWIN_MASK] =
                                !crate::vm::to_int32(w[src as usize & KWIN_MASK]) as f64
                        }
                        KOp::Br { target } => branch!(target),
                        KOp::BrCmp {
                            cmp,
                            a,
                            b,
                            if_true,
                            target,
                        } => {
                            if knum_cmp(cmp, w[a as usize & KWIN_MASK], w[b as usize & KWIN_MASK])
                                == if_true
                            {
                                branch!(target)
                            }
                        }
                        KOp::BrCmpK {
                            cmp,
                            a,
                            k,
                            if_true,
                            target,
                        } => {
                            if knum_cmp(cmp, w[a as usize & KWIN_MASK], k) == if_true {
                                branch!(target)
                            }
                        }
                        KOp::BrFalsy { src, target } => {
                            if !knum_truthy(w[src as usize & KWIN_MASK]) {
                                branch!(target)
                            }
                        }
                        KOp::BrTruthy { src, target } => {
                            if knum_truthy(w[src as usize & KWIN_MASK]) {
                                branch!(target)
                            }
                        }
                        KOp::CmpSet { cmp, dst, a, b } => {
                            w[dst as usize & KWIN_MASK] = if knum_cmp(
                                cmp,
                                w[a as usize & KWIN_MASK],
                                w[b as usize & KWIN_MASK],
                            ) {
                                1.0
                            } else {
                                0.0
                            }
                        }
                        KOp::BoolNot { dst, src } => {
                            w[dst as usize & KWIN_MASK] =
                                if knum_truthy(w[src as usize & KWIN_MASK]) {
                                    0.0
                                } else {
                                    1.0
                                }
                        }
                        KOp::Math1 { kind, dst, src } => {
                            w[dst as usize & KWIN_MASK] = kmath1(kind, w[src as usize & KWIN_MASK])
                        }
                        KOp::Math2 { kind, dst, a, b } => {
                            w[dst as usize & KWIN_MASK] =
                                kmath2(kind, w[a as usize & KWIN_MASK], w[b as usize & KWIN_MASK])
                        }
                        KOp::Mov2 { d1, s1, d2, s2 } => {
                            w[d1 as usize & KWIN_MASK] = w[s1 as usize & KWIN_MASK];
                            w[d2 as usize & KWIN_MASK] = w[s2 as usize & KWIN_MASK];
                            pc += 1;
                        }
                        KOp::ArithAdd {
                            kind,
                            dst,
                            a,
                            b,
                            d2,
                            a2,
                            b2,
                        } => {
                            w[dst as usize & KWIN_MASK] = number_arith_raw(
                                w[a as usize & KWIN_MASK],
                                w[b as usize & KWIN_MASK],
                                kind,
                            );
                            w[d2 as usize & KWIN_MASK] =
                                w[a2 as usize & KWIN_MASK] + w[b2 as usize & KWIN_MASK];
                            pc += 1;
                        }
                        KOp::AddKBr { dst, a, k, target } => {
                            w[dst as usize & KWIN_MASK] = w[a as usize & KWIN_MASK] + k;
                            branch!(target)
                        }
                        KOp::ArithKAdd {
                            kind,
                            dst,
                            a,
                            k,
                            d2,
                            a2,
                            b2,
                        } => {
                            w[dst as usize & KWIN_MASK] =
                                number_arith_raw(w[a as usize & KWIN_MASK], k, kind);
                            w[d2 as usize & KWIN_MASK] =
                                w[a2 as usize & KWIN_MASK] + w[b2 as usize & KWIN_MASK];
                            pc += 1;
                        }
                        KOp::SelfCall {
                            dst,
                            base: abase,
                            argc: _,
                            callee,
                        } => {
                            // Mirror the generic per-call depth guard: an
                            // overflow abandons the pure activation; the generic
                            // rerun then recurses to the same depth and raises
                            // the RangeError.
                            if self.call_depth + calls.len() + 1 > self.max_call_depth {
                                break 'outer RecOut::Abandon;
                            }
                            poll_interrupt!();
                            let t = cur_map[callee as usize] as usize;
                            break Act::Call { t, abase, dst };
                        }
                        KOp::Ret { src, boolean } => {
                            // Entry verified every member's Ret type against the
                            // family's (`ret_bool`); registers carry booleans as
                            // exactly 0.0/1.0, so the raw value moves across.
                            debug_assert_eq!(boolean, ret_bool);
                            break Act::Ret {
                                v: w[src as usize & KWIN_MASK],
                            };
                        }
                        // Ops rec-mode translation promised it never emits —
                        // a tier bug. Recursive kernels are PURE (registers
                        // only), so abandoning the activation is safe and the
                        // generic rerun produces the correct result; never a
                        // process abort.
                        KOp::ArrayPush { .. }
                        | KOp::ArrayPop { .. }
                        | KOp::LoadElem { .. }
                        | KOp::StoreElem { .. }
                        | KOp::LoadLen { .. }
                        | KOp::StrLen { .. }
                        | KOp::CharCodeAt { .. }
                        | KOp::LoadElemAdd { .. }
                        | KOp::LoadElemArith { .. }
                        | KOp::LenBrCmp { .. }
                        | KOp::LoadProp { .. }
                        | KOp::StoreProp { .. }
                        | KOp::CallKernel { .. }
                        | KOp::Exit { .. } => break 'outer RecOut::Abandon,
                    }
                    pc += 1;
                };
                // Window-crossing steps run over the full buffer (the fixed
                // window borrow has ended): populate the callee window / write
                // the return value into the caller's dst. Same-member switches
                // re-enter the window loop directly; a member change re-hoists.
                match act {
                    Act::Call { t, abase, dst } => {
                        let new_base = base + KWIN;
                        if regs.len() < new_base + KWIN {
                            regs.resize(new_base + KWIN, 0.0);
                        }
                        // Arguments MOVE from the call site's contiguous
                        // registers (translation guarantees argc covers every
                        // consumed index — the entry cross-check re-verified it
                        // against the RESOLVED callee), upvalues from the
                        // member's entry snapshot, locals are scratch
                        // (store-before-read proven at translation).
                        let (lo, hi) = regs.split_at_mut(new_base);
                        let caller = &lo[base..];
                        let cw = &mut hi[..KWIN];
                        for &(r, a) in &fam.arg_slots[t] {
                            cw[r] = caller[abase as usize + a];
                        }
                        for &(r, _, v) in &fam.uv_snaps[t] {
                            cw[r] = v;
                        }
                        calls.push((cur as u8, pc as u16 + 1, dst, base as u32));
                        base = new_base;
                        pc = 0;
                        if t == cur {
                            continue 'win;
                        }
                        cur = t;
                        continue 'outer;
                    }
                    Act::Ret { v } => match calls.pop() {
                        Some((cf, ret_pc, dst, prev)) => {
                            base = prev as usize;
                            regs[base + (dst as usize)] = v;
                            pc = ret_pc as usize;
                            if cf as usize == cur {
                                continue 'win;
                            }
                            cur = cf as usize;
                            continue 'outer;
                        }
                        None => {
                            break 'outer RecOut::Done(if ret_bool {
                                Value::Bool(v != 0.0)
                            } else {
                                Value::Number(v)
                            })
                        }
                    },
                }
            }
        };
        self.kernel_regs = regs;
        calls.clear();
        self.rec_calls = calls;
        self.park_rec_family(fam);
        match out {
            RecOut::Done(v) => Some(Ok(v)),
            RecOut::Abandon => None,
            RecOut::Interrupted => {
                self.op_budget = Some(0);
                Some(Err(self.throw_range("execution interrupted")))
            }
        }
    }

    /// Take a cached, VALIDATED family for entry closure `bf`, or `None`
    /// (miss, or a dynamic check failed — the entry is dropped and the
    /// caller re-resolves, which is the uncached path and may itself
    /// decline).
    fn take_rec_family(&mut self, bf: &Rc<BytecodeFunction>) -> Option<Box<RecFamily>> {
        let i = self
            .rec_families
            .iter()
            .position(|f| Rc::ptr_eq(&f.funcs[0], bf))?;
        let mut fam = self.rec_families.swap_remove(i);
        if self.validate_rec_family(&mut fam) {
            Some(fam)
        } else {
            None
        }
    }

    /// Re-verify a cached family's DYNAMIC facts and refresh its upvalue
    /// snapshots. Static facts (kernel presence, Ret types, argc coverage,
    /// window sizes) live on immutable protos pinned by the identity checks,
    /// so they never need re-checking.
    fn validate_rec_family(&self, fam: &mut RecFamily) -> bool {
        {
            let g = self.realm.global.borrow();
            for c in fam.global_checks.iter() {
                let ok = matches!(
                    g.own_get_index(c.slot as usize),
                    Some((
                        k,
                        PropRef {
                            kind: PropertyKind::Data { value: Value::Object(o), .. },
                            ..
                        },
                    )) if *k == c.key && matches!(
                        &o.borrow().internal,
                        Internal::Function(FunctionInner::Bytecode(bf2))
                            if Rc::ptr_eq(bf2, &fam.funcs[c.func as usize])
                    )
                );
                if !ok {
                    return false;
                }
            }
        }
        for &(m, u, target) in fam.upval_checks.iter() {
            let f = &fam.funcs[m as usize];
            let ok = matches!(
                &*f.upvalues[u as usize].borrow(),
                Value::Object(o) if matches!(
                    &o.borrow().internal,
                    Internal::Function(FunctionInner::Bytecode(bf2))
                        if Rc::ptr_eq(bf2, &fam.funcs[target as usize])
                )
            );
            if !ok {
                return false;
            }
        }
        for &m in fam.math_members.iter() {
            let k = fam.funcs[m as usize]
                .proto
                .fn_kernel
                .as_ref()
                .expect("family member");
            if !self.kernel_math_ok(&k.math_used) {
                return false;
            }
        }
        // Refresh upvalue snapshots: cells can change BETWEEN activations
        // (never during one — kernels contain no calls).
        let RecFamily {
            funcs,
            uv_snaps,
            uv_flat,
            ..
        } = fam;
        let mut flat = 0usize;
        for (f, uvs) in funcs.iter().zip(uv_snaps.iter_mut()) {
            for (_, u, v) in uvs.iter_mut() {
                match &*f.upvalues[*u as usize].borrow() {
                    Value::Number(n) => {
                        *v = *n;
                        uv_flat[flat] = *n;
                        flat += 1;
                    }
                    _ => return false,
                }
            }
        }
        true
    }

    /// Park a family back in the cache (MRU at the tail, bounded). Eviction
    /// only ever costs the evicted entry a re-resolution on its next call.
    fn park_rec_family(&mut self, fam: Box<RecFamily>) {
        const REC_FAMILY_CACHE_CAP: usize = 8;
        if self.rec_families.len() >= REC_FAMILY_CACHE_CAP {
            self.rec_families.remove(0);
        }
        self.rec_families.push(fam);
    }

    /// Resolve the recursion family for entry closure `bf` from scratch
    /// (`funcs[0]` = `bf`), recording the identity checks a cache hit will
    /// re-verify. `None` = the family declines kernelization (this
    /// activation runs generically); nothing is cached on decline.
    fn build_rec_family(&self, bf: &Rc<BytecodeFunction>) -> Option<Box<RecFamily>> {
        let ret_bool = bf.proto.fn_kernel.as_ref()?.ret_bool;
        let mut funcs: Vec<Rc<BytecodeFunction>> = vec![bf.clone()];
        // callee_map[j][c] = funcs index for member j's SelfCall callee c
        // (c = 0 is j itself; c = 1 + i is j's rec.globals[i]).
        let mut callee_map: Vec<Vec<u8>> = Vec::new();
        let mut global_checks: Vec<RecGlobalCheck> = Vec::new();
        let mut upval_checks: Vec<(u8, u32, u8)> = Vec::new();
        let mut math_members: Vec<u8> = Vec::new();
        let mut wl = 0usize;
        while wl < funcs.len() {
            if funcs.len() > 8 {
                return None;
            }
            let f = funcs[wl].clone();
            let k = f.proto.fn_kernel.as_ref()?;
            // No member may write cells: the windowed executor snapshots
            // upvalues once per member and the family cache treats them as
            // activation constants. (Recursive members can't have writes —
            // translation declines — but a NON-recursive helper pulled in as
            // a call target can.)
            if !k.uv_writes.is_empty() {
                return None;
            }
            // Every member's Ret type must match the entry kernel's: a
            // mismatched value would land in a caller register of the wrong
            // static type. (Also rejects mixed-type non-recursive members.)
            if k.code
                .iter()
                .any(|op| matches!(op, KOp::Ret { boolean, .. } if *boolean != ret_bool))
            {
                return None;
            }
            // Self references must hold for THIS member's closure.
            if let Some(rec) = k.rec.as_deref() {
                for r in rec.self_refs.iter() {
                    match r {
                        crate::bytecode::SelfRefKind::Global(name) => {
                            let g = self.realm.global.borrow();
                            match g.own_get_full(&PropertyKey::str(name)) {
                                Some((
                                    slot,
                                    key,
                                    PropRef {
                                        kind:
                                            PropertyKind::Data {
                                                value: Value::Object(o),
                                                ..
                                            },
                                        ..
                                    },
                                )) if matches!(
                                    &o.borrow().internal,
                                    Internal::Function(FunctionInner::Bytecode(bf2))
                                        if Rc::ptr_eq(bf2, &f)
                                ) =>
                                {
                                    global_checks.push(RecGlobalCheck {
                                        // The MAP's key, so validation's
                                        // equality hits the Rc fast path.
                                        key: key.clone(),
                                        slot: u32::try_from(slot).ok()?,
                                        func: wl as u8,
                                    });
                                }
                                _ => return None,
                            }
                        }
                    }
                }
            }
            if !k.math_used.is_empty() {
                if !self.kernel_math_ok(&k.math_used) {
                    return None;
                }
                math_members.push(wl as u8);
            }
            // Resolve this member's mutual-recursion partners.
            let mut cmap: Vec<u8> = vec![wl as u8];
            if let Some(rec) = k.rec.as_deref() {
                for name in rec.globals.iter() {
                    let (bf2, slot, key) = {
                        let g = self.realm.global.borrow();
                        match g.own_get_full(&PropertyKey::str(name)) {
                            Some((
                                slot,
                                key,
                                PropRef {
                                    kind:
                                        PropertyKind::Data {
                                            value: Value::Object(o),
                                            ..
                                        },
                                    ..
                                },
                            )) => match &o.borrow().internal {
                                Internal::Function(FunctionInner::Bytecode(bf2))
                                    if !bf2.is_class_ctor
                                        && !bf2.proto.kind.is_generator()
                                        && !bf2.proto.kind.is_async() =>
                                {
                                    (bf2.clone(), slot, key.clone())
                                }
                                _ => return None,
                            },
                            _ => return None,
                        }
                    };
                    bf2.proto.fn_kernel.as_ref()?;
                    let idx = match funcs.iter().position(|x| Rc::ptr_eq(x, &bf2)) {
                        Some(i) => i,
                        None => {
                            funcs.push(bf2);
                            funcs.len() - 1
                        }
                    };
                    global_checks.push(RecGlobalCheck {
                        key,
                        slot: u32::try_from(slot).ok()?,
                        func: idx as u8,
                    });
                    cmap.push(u8::try_from(idx).ok()?);
                }
                // UPVALUE callees (function-scoped self/mutual recursion):
                // whatever plain sync bytecode closure with a function
                // kernel the cell holds joins the family — the member
                // itself for a self-capture, a partner for `isEven`/`isOdd`
                // pairs. The (member, upvalue, resolved) triple is
                // re-verified per activation, so a reassigned cell declines.
                for &u in rec.upvalues.iter() {
                    let cell = f.upvalues.get(u as usize)?;
                    let bf2 = match &*cell.borrow() {
                        Value::Object(o) => match &o.borrow().internal {
                            Internal::Function(FunctionInner::Bytecode(bf2))
                                if !bf2.is_class_ctor
                                    && !bf2.proto.kind.is_generator()
                                    && !bf2.proto.kind.is_async() =>
                            {
                                bf2.clone()
                            }
                            _ => return None,
                        },
                        _ => return None,
                    };
                    bf2.proto.fn_kernel.as_ref()?;
                    let idx = match funcs.iter().position(|x| Rc::ptr_eq(x, &bf2)) {
                        Some(i) => i,
                        None => {
                            funcs.push(bf2);
                            funcs.len() - 1
                        }
                    };
                    upval_checks.push((wl as u8, u, u8::try_from(idx).ok()?));
                    cmap.push(u8::try_from(idx).ok()?);
                }
            }
            callee_map.push(cmap);
            wl += 1;
        }

        // --- Per-member tables: window size, arg slots, upvalue snapshots
        // (a member's upvalue cells are activation constants: nothing inside
        // a kernel can write a cell). Then cross-check every call site's
        // argc against its RESOLVED callee's consumption.
        let n = funcs.len();
        let mut arg_slots: Vec<Vec<(usize, usize)>> = Vec::with_capacity(n);
        let mut uv_snaps: Vec<Vec<(usize, u32, f64)>> = Vec::with_capacity(n);
        for f in funcs.iter() {
            let k = f.proto.fn_kernel.as_ref()?;
            let mut aslots = Vec::new();
            let mut uvs = Vec::new();
            for (r, slot) in k.locals.iter().enumerate() {
                match slot {
                    crate::bytecode::KSlot::Arg(a) => aslots.push((r, *a as usize)),
                    crate::bytecode::KSlot::Upvalue(u) => {
                        match &*f.upvalues.get(*u as usize)?.borrow() {
                            Value::Number(v) => uvs.push((r, *u, *v)),
                            _ => return None,
                        }
                    }
                    crate::bytecode::KSlot::Local(_) => {}
                }
            }
            arg_slots.push(aslots);
            uv_snaps.push(uvs);
        }
        let uv_flat: Vec<f64> = uv_snaps
            .iter()
            .flat_map(|uvs| uvs.iter().map(|&(_, _, v)| v))
            .collect();
        for (j, f) in funcs.iter().enumerate() {
            let k = f.proto.fn_kernel.as_ref()?;
            for op in k.code.iter() {
                if let KOp::SelfCall { argc, callee, .. } = op {
                    let t = *callee_map[j].get(*callee as usize)? as usize;
                    let tk = funcs[t].proto.fn_kernel.as_ref()?;
                    if u32::from(*argc) < tk.args_used {
                        return None;
                    }
                }
            }
        }
        Some(Box::new(RecFamily {
            funcs,
            callee_map,
            arg_slots,
            uv_snaps,
            uv_flat,
            global_checks,
            upval_checks,
            math_members,
            ret_bool,
            #[cfg(feature = "jit")]
            native: None,
        }))
    }

    /// Prepare a callback for REPEATED calls from a native higher-order
    /// builtin (sort's comparator, map/filter/reduce/... callbacks): the
    /// invocation-invariant parts of the `run_fn_kernel` entry — callee
    /// resolution to a plain bytecode function with a non-recursive function
    /// kernel, the trace/accounting/depth checks, the register allocation —
    /// run ONCE here instead of on every element. `None` means the callback
    /// has no usable kernel; the caller just uses `Vm::call` per element,
    /// exactly as before.
    ///
    /// The prepared calls all happen at the builtin's (constant) call depth,
    /// so a single depth check mirrors the per-call guard — the same
    /// argument as the loop-kernel pinned-callee path. Tracing and per-op
    /// accounting are host-controlled (no JS between two prepared calls can
    /// enable them), so they too are entry checks; everything user code CAN
    /// change between elements is re-checked per call in
    /// [`Vm::exec_prepared_kernel`].
    pub(crate) fn prepare_kernel_callback(&mut self, func: &Value) -> Option<PreparedKernel> {
        let Value::Object(o) = func else { return None };
        let bf = {
            let b = o.borrow();
            match &b.internal {
                Internal::Function(FunctionInner::Bytecode(bf)) if !bf.is_class_ctor => bf.clone(),
                _ => return None,
            }
        };
        let kind = bf.proto.kind;
        if kind.is_generator() || kind.is_async() {
            return None;
        }
        {
            let k = bf.proto.fn_kernel.as_ref()?;
            // No upvalue writes: the prepared paths snapshot upvalues per
            // call (or once per sort) and never flush, so a cell-writing
            // callback falls back to the generic `Vm::call` per element.
            if k.rec.is_some() || !k.uv_writes.is_empty() {
                return None;
            }
        }
        if self.op_budget.is_some() || self.trace_sink.is_some() {
            return None;
        }
        if self.call_depth + 1 > self.max_call_depth {
            return None;
        }
        #[cfg(feature = "jit")]
        let native = if self.jit_enabled {
            crate::jit::native_for(bf.proto.fn_kernel.as_ref().expect("checked above"), &[])
        } else {
            None
        };
        Some(PreparedKernel {
            regs: [0.0; KWIN],
            poll: 0,
            interrupt: self.interrupt.clone(),
            bf,
            #[cfg(feature = "jit")]
            native,
        })
    }

    /// One prepared call (see [`Vm::prepare_kernel_callback`]). `None` = a
    /// per-call guard failed — a non-`Number` argument or upvalue, per-op
    /// accounting installed, a non-canonical `Math` — and the caller falls
    /// back to the generic `Vm::call` for THIS element (keeping the handle
    /// for the next). `Some` is the call's exact result, bit-identical to
    /// the generic path by the `run_fn_kernel` argument.
    ///
    /// Math and upvalues are re-checked/re-read on EVERY call, unlike inside
    /// a single kernel activation: user code can run between two prepared
    /// calls (an element's getter or `valueOf` on the generic fallback path)
    /// and patch `Math` or write a captured cell.
    pub(crate) fn exec_prepared_kernel(
        &mut self,
        p: &mut PreparedKernel,
        args: &[Value],
    ) -> Option<Result<Value, Value>> {
        if self.op_budget.is_some() {
            return None;
        }
        let k = p.bf.proto.fn_kernel.as_ref().expect("prepared");
        if !k.math_used.is_empty() && !self.kernel_math_ok(&k.math_used) {
            return None;
        }
        for (r, slot) in k.locals.iter().enumerate() {
            match slot {
                crate::bytecode::KSlot::Arg(a) => match args.get(*a as usize) {
                    Some(Value::Number(n)) => p.regs[r & KWIN_MASK] = *n,
                    _ => return None,
                },
                // Register scratch: translation proved a store dominates
                // every read, so a stale value from the previous call is
                // never observable.
                crate::bytecode::KSlot::Local(_) => {}
                crate::bytecode::KSlot::Upvalue(u) => match &*p.bf.upvalues[*u as usize].borrow() {
                    Value::Number(n) => p.regs[r & KWIN_MASK] = *n,
                    _ => return None,
                },
            }
        }
        // Poll the cooperative interrupt flag per CALL as well as on kernel
        // back-edges: a tiny comparator body has no back-edge, and the native
        // merge loop between calls never ticks — without this, a hostile
        // n·log n sort would be uninterruptible.
        p.poll = p.poll.wrapping_add(1);
        if p.poll & 0xFF == 0 {
            if let Some(flag) = &p.interrupt {
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    self.op_budget = Some(0);
                    return Some(Err(self.throw_range("execution interrupted")));
                }
            }
        }
        // Cranelift tier (`jit` feature, `Vm::jit_enabled`): the same
        // contract as the `run_fn_kernel` seam — the prepared callback's
        // body runs as native code per call, stopping at a `Ret` (typed
        // result from the same register) or an interrupt.
        #[cfg(feature = "jit")]
        if self.jit_enabled {
            if let Some(native) = &p.native {
                let mut jctx = crate::jit::JitCtx::empty();
                let stopped_at = native.run(&mut p.regs, p.interrupt.as_deref(), &mut jctx);
                if stopped_at >= 0 {
                    if let KOp::Ret { src, boolean } = k.code[stopped_at as usize] {
                        return Some(Ok(if boolean {
                            Value::Bool(p.regs[src as usize & KWIN_MASK] != 0.0)
                        } else {
                            Value::Number(p.regs[src as usize & KWIN_MASK])
                        }));
                    }
                    // Tier bug (`FnKernelOut::BadOp`'s handling): the kernel
                    // is pure, so decline to the generic call path.
                    return None;
                }
                // Interrupted on a native back-edge poll.
                self.op_budget = Some(0);
                return Some(Err(self.throw_range("execution interrupted")));
            }
        }
        match exec_fn_kernel_code(&k.code, &mut p.regs, &p.interrupt, &mut p.poll) {
            FnKernelOut::Ret(v) => Some(Ok(v)),
            FnKernelOut::Interrupted => {
                // Same latch-and-unwind as an interrupted kernel back-edge:
                // zero the budget so a JS catch cannot resume execution.
                self.op_budget = Some(0);
                Some(Err(self.throw_range("execution interrupted")))
            }
            // Tier bug; the kernel is pure, so declining re-runs the callback
            // generically with correct semantics.
            FnKernelOut::BadOp => None,
        }
    }

    /// Run one array-HOF loop (`forEach`/`map`/`filter`/`reduce`) as a
    /// single native BATCH — the mode's synthetic loop kernel
    /// ([`crate::jit::batch_kernel`]) with the callback's function kernel
    /// inlined at its `CallKernel` site — instead of one prepared call per
    /// element. `None` = the batch is unavailable (tier off, callback or
    /// receiver outside the batchable shape, compile declined); the caller
    /// runs its existing generic loop from `start` unchanged.
    ///
    /// Soundness rests on one property: NO USER CODE RUNS BETWEEN BATCH
    /// ELEMENTS. The callback is a pure register program (no calls, no cell
    /// writes — `prepare_kernel_callback`'s conditions), and everything
    /// else in the loop is engine code, so the entry checks that
    /// `exec_prepared_kernel` must re-verify per call (canonical `Math`,
    /// all-`Number` upvalues, no op budget) hold for the whole run — the
    /// same argument as [`Vm::prime_prepared_cmp`]. Any element the kernel
    /// cannot handle (a hole, a non-`Number`, an out-of-window index) bails
    /// BEFORE completing its op, and the caller's generic loop resumes at
    /// that index; a bail after the element's callback ran (`filter`'s
    /// push, `map`'s output store — both practically unreachable) re-runs
    /// only that one PURE call, which is unobservable. The interrupt is
    /// polled on the loop back-edge at the interpreter's cadence.
    ///
    /// `output` (map/filter) must be the freshly species-created result
    /// array, validated here to be the default-species shape: a plain
    /// unshadowed dense array on the canonical prototype — `map`'s all
    /// holes at exactly `len` (its slots take direct tag+payload writes),
    /// `filter`'s empty (its pushes append through the shared push core).
    /// Nothing can reach either mid-batch, and the end state is exactly
    /// what the generic loop leaves.
    #[cfg(feature = "jit")]
    #[expect(
        clippy::too_many_arguments,
        reason = "one seam shared by four builtins, each passing its own state"
    )]
    pub(crate) fn hof_batch(
        &mut self,
        mode: crate::jit::BatchMode,
        input: &Value,
        output: Option<&Value>,
        len: f64,
        start: f64,
        acc0: f64,
        cb: &Value,
    ) -> Option<HofBatchOut> {
        use crate::jit::{BatchMode as BM, ElemView};
        if !self.jit_enabled {
            return None;
        }
        let Value::Object(in_obj) = input else {
            return None;
        };
        // The input must be a base the element path serves: a dense
        // unshadowed array or a numeric typed array. Anything else would
        // bail at `start` and make the batch pure overhead.
        let in_kind = crate::jit::elem_kind_code(in_obj, true);
        if in_kind == ElemView::NONE {
            return None;
        }
        let prep = self.prepare_kernel_callback(cb)?;
        let bf = prep.bf;
        let ck = bf.proto.fn_kernel.as_ref().expect("prepared");
        if ck.args_used > u32::from(mode.argc()) {
            return None;
        }
        if !ck.math_used.is_empty() && !self.kernel_math_ok(&ck.math_used) {
            return None;
        }
        // Output shape validation (see the doc comment above).
        let mut out_kind = ElemView::NONE;
        if let Some(out) = output {
            let Value::Object(o) = out else { return None };
            let b = o.borrow();
            if !b.own_is_empty()
                || !b.extensible
                || !b
                    .proto
                    .as_ref()
                    .is_some_and(|p| p.ptr_eq(&self.realm.array_proto))
            {
                return None;
            }
            let Internal::Array(vec) = &b.internal else {
                return None;
            };
            match mode {
                BM::Map => {
                    if vec.len() as f64 != len
                        || !vec.iter().all(|v| matches!(v, Value::Hole))
                        || !crate::jit::dense_layout_ok()
                    {
                        return None;
                    }
                    out_kind = ElemView::DENSE_W;
                }
                BM::Filter if !vec.is_empty() => return None,
                _ => {}
            }
        }
        // The mode's synthetic kernel for THIS callback (cached on the
        // callback's kernel so its compiled code — which inlines and
        // identity-checks exactly this proto — is found again).
        let bk = ck.batch[mode.idx()]
            .get_or_init(|| Rc::new(crate::jit::batch_kernel(mode)))
            .clone();
        let callee_bfs = [(bf.clone(), KWIN as u32)];
        let elem_kinds = [in_kind, out_kind];
        let native = crate::jit::native_for_batch(
            &bk,
            &callee_bfs,
            &elem_kinds[..mode.n_oslots()],
            mode.bool_ret_ok(),
        )?;
        // Register buffer: batch window 0, then the callback's window with
        // its once-per-batch upvalue snapshot (all-Number, like every
        // pinned-callee path).
        let mut regs = vec![0.0f64; 2 * KWIN];
        regs[crate::jit::BREG_I as usize] = start;
        regs[crate::jit::BREG_LEN as usize] = len;
        regs[crate::jit::BREG_ACC as usize] = acc0;
        for (r, slot) in ck.locals.iter().enumerate() {
            if let crate::bytecode::KSlot::Upvalue(u) = slot {
                match &*bf.upvalues[*u as usize].borrow() {
                    Value::Number(n) => regs[KWIN + r] = *n,
                    _ => return None,
                }
            }
        }
        // Activation tables, alive exactly across the native run. The input
        // view is granted its dense form even though the kernel pushes /
        // stores elements: those ops target ONLY the output oslot (fixed in
        // the synthetic program), which is a different, freshly-created
        // array — so the input's storage cannot move mid-batch.
        let objs: Vec<crate::value::JsObject> = match output {
            Some(Value::Object(o)) => vec![*in_obj, *o],
            _ => vec![*in_obj],
        };
        let mut ta_tab: Vec<ElemView> = Vec::with_capacity(2);
        ta_tab.push(crate::jit::elem_view(in_obj, true));
        if objs.len() == 2 {
            if out_kind == ElemView::DENSE_W {
                let mut b = objs[1].borrow_mut();
                let Internal::Array(vec) = &mut b.internal else {
                    return None;
                };
                // Raw view over the hole-filled result storage: written
                // (never read) by native code while `objs` keeps the array
                // alive; no push targets it, so it never reallocates. The
                // `RefMut` drops before the native call.
                ta_tab.push(ElemView {
                    ptr: vec.as_mut_ptr() as *mut u8,
                    len: vec.len() as u64,
                    kind: ElemView::DENSE_W,
                });
            } else {
                ta_tab.push(ElemView::none());
            }
        }
        let interrupt = self.interrupt.clone();
        let mut ctx = crate::jit::JitCtx {
            sstr: std::ptr::null(),
            objs: objs.as_ptr(),
            n_objs: objs.len() as u64,
            ta: ta_tab.as_ptr(),
            array_proto: if matches!(mode, BM::Filter) {
                &self.realm.array_proto
            } else {
                std::ptr::null()
            },
            scratch: 0.0,
            depth: 0,
            abandon: 0,
            poll: 0,
            rec_uv: std::ptr::null(),
        };
        let code = native.run(&mut regs, interrupt.as_deref(), &mut ctx);
        if code < 0 {
            // Same latch-and-unwind as an interpreter-tier poll hit; the
            // caller raises the standard RangeError.
            self.op_budget = Some(0);
            return Some(HofBatchOut::Interrupted);
        }
        if code as usize == mode.done_pc() {
            return Some(HofBatchOut::Done(regs[crate::jit::BREG_ACC as usize]));
        }
        if mode.found_pc() == Some(code as usize) {
            return Some(HofBatchOut::Found {
                index: regs[crate::jit::BREG_I as usize],
            });
        }
        Some(HofBatchOut::Resume {
            index: regs[crate::jit::BREG_I as usize],
            acc: regs[crate::jit::BREG_ACC as usize],
        })
    }

    /// Verify the guards `exec_prepared_kernel` re-checks per call — no op
    /// accounting, canonical `Math`, all-`Number` upvalues (pre-loaded into
    /// the registers here) — ONCE, for a run during which no user code can
    /// execute between calls: the all-Number sort specialization, where
    /// every value fed to the comparator is a raw `f64` and everything
    /// between two comparator calls is engine Rust + the pure kernel, so
    /// nothing can patch `Math`, write a captured cell, or install a budget
    /// mid-run. Returns the register indices of the two comparator
    /// parameters (`None` for a parameter the body never consumes); `None`
    /// overall declines the specialization.
    pub(crate) fn prime_prepared_cmp(
        &self,
        p: &mut PreparedKernel,
    ) -> Option<(Option<usize>, Option<usize>)> {
        if self.op_budget.is_some() {
            return None;
        }
        let k = p.bf.proto.fn_kernel.as_ref().expect("prepared");
        if !k.math_used.is_empty() && !self.kernel_math_ok(&k.math_used) {
            return None;
        }
        let mut ra = None;
        let mut rb = None;
        for (r, slot) in k.locals.iter().enumerate() {
            match slot {
                crate::bytecode::KSlot::Arg(0) => ra = Some(r),
                crate::bytecode::KSlot::Arg(1) => rb = Some(r),
                // Consumes a third argument the comparator is never given.
                crate::bytecode::KSlot::Arg(_) => return None,
                crate::bytecode::KSlot::Local(_) => {}
                crate::bytecode::KSlot::Upvalue(u) => match &*p.bf.upvalues[*u as usize].borrow() {
                    Value::Number(n) => p.regs[r & KWIN_MASK] = *n,
                    _ => return None,
                },
            }
        }
        Some((ra, rb))
    }

    /// One primed comparator call over raw `f64`s (see
    /// [`Vm::prime_prepared_cmp`]): write the two parameter registers, run
    /// the kernel, fold the `Number`/`Bool` result to the sort's -1/0/1
    /// (NaN → 0, as SortCompare's ToNumber+comparison does). The per-call
    /// interrupt poll stands in for the native merge loop, which never
    /// ticks.
    pub(crate) fn exec_prepared_cmp_f64(
        &mut self,
        p: &mut PreparedKernel,
        regs_ab: (Option<usize>, Option<usize>),
        x: f64,
        y: f64,
    ) -> Result<i32, Value> {
        if let Some(r) = regs_ab.0 {
            p.regs[r & KWIN_MASK] = x;
        }
        if let Some(r) = regs_ab.1 {
            p.regs[r & KWIN_MASK] = y;
        }
        p.poll = p.poll.wrapping_add(1);
        let interrupted = if p.poll & 0xFF == 0 {
            if let Some(flag) = &p.interrupt {
                flag.load(std::sync::atomic::Ordering::Relaxed)
            } else {
                false
            }
        } else {
            false
        };
        let k = p.bf.proto.fn_kernel.as_ref().expect("prepared");
        let ret = if interrupted {
            FnKernelOut::Interrupted
        } else {
            exec_fn_kernel_code(&k.code, &mut p.regs, &p.interrupt, &mut p.poll)
        };
        match ret {
            FnKernelOut::Ret(Value::Number(n)) => Ok(if n < 0.0 {
                -1
            } else if n > 0.0 {
                1
            } else {
                0
            }),
            FnKernelOut::Ret(Value::Bool(b)) => Ok(if b { 1 } else { 0 }),
            // Tier bugs (a non-Number/Bool return, or an op fn-mode
            // translation never emits). The primed sort loop has no generic
            // per-call fallback, so surface a catchable internal error rather
            // than aborting the process.
            FnKernelOut::Ret(_) => {
                Err(self.throw_internal("function kernel returned a non-Number, non-Bool value"))
            }
            FnKernelOut::BadOp => {
                Err(self.throw_internal("unsupported op in a primed comparator kernel"))
            }
            FnKernelOut::Interrupted => {
                self.op_budget = Some(0);
                Err(self.throw_range("execution interrupted"))
            }
        }
    }

    fn describe(&self, v: &Value) -> String {
        match v {
            Value::Undefined | Value::Uninitialized | Value::Hole => "undefined".into(),
            Value::Null => "null".into(),
            Value::String(s) => format!("\"{}\"", s.as_str()),
            Value::Number(n) => number_to_string(*n),
            Value::Bool(b) => b.to_string(),
            Value::Symbol(_) => "Symbol".into(),
            Value::BigInt(_) => "BigInt".into(),
            Value::Object(_) => "object".into(),
        }
    }

    pub fn call_object(
        &mut self,
        obj: &JsObject,
        this: Value,
        args: &[Value],
        new_target: Value,
    ) -> Result<Value, Value> {
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            self.call_depth -= 1;
            return Err(self.throw_range("Maximum call stack size exceeded"));
        }
        self.gc_block += 1;
        let result = self.call_object_inner(obj, this, args, new_target);
        self.gc_block -= 1;
        self.call_depth -= 1;
        result
    }

    fn call_object_inner(
        &mut self,
        obj: &JsObject,
        this: Value,
        args: &[Value],
        new_target: Value,
    ) -> Result<Value, Value> {
        // Extract the function kind / data without holding the borrow across the
        // recursive call.
        enum Disp {
            Native(NativeFn),
            Bytecode(Rc<BytecodeFunction>),
            Bound(JsObject, Value, Vec<Value>),
        }
        let disp = {
            let b = obj.borrow();
            match b.as_function() {
                Some(FunctionInner::Native(nf)) => Disp::Native(nf.func.clone()),
                Some(FunctionInner::Bytecode(bf)) => Disp::Bytecode(bf.clone()),
                Some(FunctionInner::Bound(bound)) => Disp::Bound(
                    bound.target,
                    bound.bound_this.clone(),
                    bound.bound_args.clone(),
                ),
                None => return Err(self.throw_type("not a function")),
            }
        };
        match disp {
            Disp::Native(f) => f(self, this, args),
            Disp::Bound(target, bthis, bargs) => {
                let mut all = bargs;
                all.extend_from_slice(args);
                self.call_object(&target, bthis, &all, new_target)
            }
            Disp::Bytecode(bf) => self.call_bytecode(obj, bf, this, args, new_target, false),
        }
    }

    /// Call `func` as an ENTRY POINT: from a point where no VM code is on
    /// the Rust stack, so the callee may collect garbage while it runs —
    /// which a long-running script, module body or agent entrypoint needs.
    /// `func`, `this` and `args` are kept alive for the duration, and the
    /// result is pinned for the caller (see [`Vm::release_host_roots`]). The
    /// caller must not hold any other unrooted object handle across the
    /// call. From anywhere else this is exactly [`Vm::call`], which never
    /// collects.
    pub fn call_entry(&mut self, func: Value, this: Value, args: &[Value]) -> Result<Value, Value> {
        if self.gc_block != 0 || self.gc_running_frames != 0 {
            return self.call(func, this, args);
        }
        let host = self.at_host_level();
        let bf = match &func {
            Value::Object(o) => match &o.borrow().internal {
                Internal::Function(FunctionInner::Bytecode(bf))
                    if !bf.is_class_ctor && !bf.proto.kind.is_generator() =>
                {
                    Some((*o, bf.clone()))
                }
                _ => None,
            },
            _ => None,
        };
        let base = self.gc_temp_roots.len();
        self.gc_temp_roots.push(func.clone());
        self.gc_temp_roots.push(this.clone());
        self.gc_temp_roots.extend_from_slice(args);
        self.gc_entry_depth += 1;
        let r = match bf {
            Some((func_obj, bf)) => {
                self.call_depth += 1;
                let r = if self.call_depth > self.max_call_depth {
                    Err(self.throw_range("Maximum call stack size exceeded"))
                } else {
                    self.call_bytecode(&func_obj, bf, this, args, Value::Undefined, true)
                };
                self.call_depth -= 1;
                r
            }
            // Natives, bound functions, proxies, generators: the generic,
            // non-collecting path.
            None => self.call(func, this, args),
        };
        self.gc_entry_depth -= 1;
        self.gc_temp_roots.truncate(base);
        if host {
            match &r {
                Ok(v) | Err(v) => self.pin_for_host(v),
            }
        }
        r
    }

    /// Run a frame from Rust code that holds no unrooted handle of its own:
    /// collectable when nothing else on the Rust stack is VM code, blocked
    /// otherwise.
    pub(crate) fn run_frame_entry(&mut self, frame: Box<Frame>) -> Flow {
        if self.gc_block == 0 && self.gc_running_frames == 0 {
            self.run_frame_gc(frame)
        } else {
            self.run_frame(frame)
        }
    }

    /// [`Vm::call_bytecode`] for a call made with collection blocked (a
    /// callback from a native function, `Function.prototype.call`, an
    /// accessor): a plain function the register loop can enter lean takes
    /// a pooled frame and starts its own activation of the loop here,
    /// without the layers of the general entry (`run_frame` and the tier
    /// choice it makes). What those layers do for such a frame is done
    /// here too: the frame counts as running, a throw records its unwind
    /// frame on the error. Everything else takes the general entry.
    #[inline(always)]
    fn call_bytecode_blocked(
        &mut self,
        func_obj: &JsObject,
        bf: Rc<BytecodeFunction>,
        this: Value,
        args: &[Value],
    ) -> Result<Value, Value> {
        debug_assert!(self.gc_block != 0);
        if !lean_callable(&bf) || self.trace_sink.is_some() {
            return self.call_bytecode(func_obj, bf, this, args, Value::Undefined, false);
        }
        self.call_lean_blocked(func_obj, bf, this, args)
    }

    /// The body of [`Vm::call_bytecode_blocked`] for a function that
    /// passed its checks.
    #[inline(always)]
    fn call_lean_blocked(
        &mut self,
        func_obj: &JsObject,
        bf: Rc<BytecodeFunction>,
        this: Value,
        args: &[Value],
    ) -> Result<Value, Value> {
        let Some(mut frame) = self.lean_frame(&bf, args) else {
            return self.call_bytecode(func_obj, bf, this, args, Value::Undefined, false);
        };
        set_value_slot(&mut frame.this, this);
        if bf.proto.uses_arguments {
            frame.func_obj = Some(*func_obj);
        }
        frame.func = bf;
        self.gc_running_frames += 1;
        let flow = self.run_reg_frame(frame);
        self.gc_running_frames -= 1;
        match flow {
            Flow::Return(v) => Ok(v),
            Flow::Throw(e) => {
                self.record_callee_unwind(func_obj, &e);
                Err(e)
            }
            Flow::Suspend(_) => Err(self.throw_type("internal: sync function suspended")),
        }
    }

    /// Look once at a function a native is about to call back many times
    /// (an array method's callback, a sort comparator): `Some` when it is
    /// a plain bytecode function, whose calls then go straight to
    /// [`Vm::call_lean_callee`].
    pub(crate) fn prepare_lean_callee(&self, f: &Value) -> Option<LeanCallee> {
        let Value::Object(o) = f else { return None };
        match &o.borrow().internal {
            Internal::Function(FunctionInner::Bytecode(bf)) if lean_callable(bf) => {
                Some(LeanCallee {
                    obj: *o,
                    bf: bf.clone(),
                })
            }
            _ => None,
        }
    }

    /// [`Vm::call`] of a prepared callee (see [`Vm::prepare_lean_callee`]):
    /// the same depth guard and collection block, without looking at the
    /// function again.
    #[inline]
    pub(crate) fn call_lean_callee(
        &mut self,
        c: &LeanCallee,
        this: Value,
        args: &[Value],
    ) -> Result<Value, Value> {
        if self.at_host_level() || self.trace_sink.is_some() {
            return self.call(Value::Object(c.obj), this, args);
        }
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            self.call_depth -= 1;
            return Err(self.throw_range("Maximum call stack size exceeded"));
        }
        self.gc_block += 1;
        let r = self.call_lean_blocked(&c.obj, c.bf.clone(), this, args);
        self.gc_block -= 1;
        self.call_depth -= 1;
        r
    }

    /// The unwind record `run_frame` makes for a frame that a throw leaves
    /// (see `run_frame_tiered`), for the function object that ran it.
    #[cold]
    #[inline(never)]
    fn record_callee_unwind(&mut self, func_obj: &JsObject, e: &Value) {
        let proto = match &func_obj.borrow().internal {
            Internal::Function(FunctionInner::Bytecode(bf)) => Rc::clone(bf.proto.get()),
            _ => unreachable!("a bytecode function stays one"),
        };
        let pos = self.throw_pos.take();
        self.record_unwind_frame(e, &proto, pos);
    }

    fn call_bytecode(
        &mut self,
        func_obj: &JsObject,
        bf: Rc<BytecodeFunction>,
        this: Value,
        args: &[Value],
        new_target: Value,
        collectable: bool,
    ) -> Result<Value, Value> {
        let kind = bf.proto.kind;
        // A class constructor is only reachable through [[Construct]] (spec
        // 10.2.1 step 2) — `C()`, `C.call(..)`, etc. all throw.
        if bf.is_class_ctor {
            return Err(self.throw_type(&format!(
                "Class constructor {} cannot be invoked without 'new'",
                bf.proto.name
            )));
        }
        if kind.is_generator() {
            return self.make_generator(func_obj, bf, this, args, new_target);
        }
        // Function kernel: frameless fast path (see `call_bytecode_vec`).
        if bf.proto.fn_kernel.is_some() {
            if let Some(r) = self.run_fn_kernel(&bf, args) {
                return r;
            }
        }
        let uses_arguments = bf.proto.uses_arguments;
        let mut frame = match self.lean_frame(&bf, args) {
            Some(mut frame) => {
                set_value_slot(&mut frame.this, this);
                set_value_slot(&mut frame.new_target, new_target);
                frame.func = bf;
                frame
            }
            None => self.make_frame(bf, this, args, new_target),
        };
        // See `call_bytecode_vec`: `func_obj` only feeds `arguments.callee`.
        if uses_arguments {
            frame.func_obj = Some(*func_obj);
        }
        let token = if self.trace_sink.is_some() {
            self.trace_enter(&frame.func.proto)
        } else {
            None
        };
        frame.trace_token = token;
        if kind.is_async() {
            // start_async owns the exit/suspend bookkeeping for this token.
            Ok(self.start_async(frame))
        } else {
            let flow = if collectable {
                self.run_frame_gc(frame)
            } else {
                self.run_frame(frame)
            };
            match flow {
                Flow::Return(v) => {
                    self.trace_exit(token, false);
                    Ok(v)
                }
                Flow::Throw(e) => {
                    self.trace_exit(token, true);
                    Err(e)
                }
                Flow::Suspend(_) => {
                    let _ = func_obj;
                    Err(self.throw_type("internal: sync function suspended"))
                }
            }
        }
    }

    /// Build the `arguments` exotic object for a frame (spec 10.4.4):
    /// indexed own properties, `length`, `@@iterator` (%Array.prototype.values%),
    /// `[object Arguments]` tag, and `callee` — the function itself for a
    /// mapped (sloppy, simple-parameter-list) frame, the %ThrowTypeError%
    /// accessor otherwise. A mapped frame's indices ALIAS the parameter
    /// cells (reads/writes flow both ways) via the `Internal::Arguments` map.
    fn make_arguments_object(&mut self, frame: &Frame) -> Value {
        self.make_arguments_object_impl(frame)
    }

    /// `Op::ArgsGet` / `ROp::ArgsGet` body: `arguments[key]` for a function
    /// whose arguments object is never built. An in-range integer key reads
    /// the argument list; anything else (a name, an out-of-range index — a
    /// lookup that continues to `Object.prototype`) goes through a freshly
    /// built arguments object, which is unmapped here because only strict
    /// functions take this path.
    pub(crate) fn args_get(&mut self, frame: &Frame, key: &Value) -> Result<Value, Value> {
        if let Value::Number(n) = key {
            let i = *n as usize;
            if i as f64 == *n {
                if let Some(v) = frame.args.get(i) {
                    return Ok(v.clone());
                }
            }
        }
        let obj = self.make_arguments_object_impl(frame);
        self.elem_get(&obj, key)
    }

    fn make_arguments_object_impl(&mut self, frame: &Frame) -> Value {
        let map: Vec<Option<Rc<RefCell<Value>>>> = {
            let p = frame.func.proto.get();
            if p.mapped_param_cells.is_empty() {
                Vec::new()
            } else {
                (0..frame.args.len().min(p.mapped_param_cells.len()))
                    .map(|i| p.mapped_param_cells[i].map(|c| frame.cells[c as usize].clone()))
                    .collect()
            }
        };
        let o = self.alloc(ObjectData::new(
            Some(self.realm.object_proto),
            Internal::Arguments(map),
        ));
        {
            let mut b = o.borrow_mut();
            for (i, v) in frame.args.iter().enumerate() {
                b.own_insert(
                    PropertyKey::from_index(i as u32),
                    Property {
                        kind: PropertyKind::Data { value: v.clone() },
                        writable: true,
                        enumerable: true,
                        configurable: true,
                    },
                );
            }
            b.own_insert(
                PropertyKey::str("length"),
                Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(frame.args.len() as f64),
                    },
                    writable: true,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        // @@iterator: %Array.prototype.values% (writable, non-enum, configurable).
        let values = self
            .realm
            .array_proto
            .borrow()
            .own_get(&PropertyKey::str("values"))
            .and_then(|p| p.value().cloned())
            .unwrap_or(Value::Undefined);
        let iter_key = PropertyKey::Sym(self.realm.symbol_iterator.clone());
        o.borrow_mut().own_insert(
            iter_key,
            Property {
                kind: PropertyKind::Data { value: values },
                writable: true,
                enumerable: false,
                configurable: true,
            },
        );
        // callee: mapped (sloppy + simple parameter list) exposes the function;
        // unmapped poisons it with the %ThrowTypeError% accessor.
        let p = frame.func.proto.get();
        let simple_params = !p.has_rest
            && (p.num_params as usize) == p.param_names.len()
            && p.param_names.iter().all(|n| !n.is_empty());
        let callee = if !p.is_strict && simple_params {
            Property {
                kind: PropertyKind::Data {
                    value: frame
                        .func_obj
                        .as_ref()
                        .map(|f| Value::Object(*f))
                        .unwrap_or(Value::Undefined),
                },
                writable: true,
                enumerable: false,
                configurable: true,
            }
        } else {
            let tte = Value::Object(self.realm.throw_type_error);
            Property {
                kind: PropertyKind::accessor(
                    crate::value::accessor_fn(&tte),
                    crate::value::accessor_fn(&tte),
                ),
                writable: false,
                enumerable: false,
                configurable: false,
            }
        };
        o.borrow_mut()
            .own_insert(PropertyKey::str("callee"), callee);
        Value::Object(o)
    }

    /// Build a SuppressedError(error, suppressed) for DisposeResources'
    /// error-chaining; falls back to `error` if the intrinsic is unusable.
    fn make_suppressed_error(&mut self, error: Value, suppressed: Value) -> Value {
        let g = Value::Object(self.realm.global);
        if let Ok(ctor) = self.get_prop(&g, &PropertyKey::str("SuppressedError")) {
            if self.is_constructor(&ctor) {
                let args = [
                    error.clone(),
                    suppressed,
                    Value::str("An error was suppressed during disposal"),
                ];
                if let Ok(se) = self.construct(&ctor, &args, &ctor.clone()) {
                    return se;
                }
            }
        }
        error
    }

    /// Cap on the pooled buffer free-list. Comfortably exceeds any realistic
    /// synchronous recursion depth (`max_call_depth` is 2000) so deep recursion
    /// keeps recycling, while a pathological churn can't retain unbounded memory.
    const VALUE_VEC_POOL_CAP: usize = 4096;

    /// Pull a cleared `Vec<Value>` from the pool, or allocate a fresh one.
    #[inline]
    pub(crate) fn take_value_vec(&mut self) -> Vec<Value> {
        self.value_vec_pool.pop().unwrap_or_default()
    }

    /// Return a buffer to the pool for reuse (clearing it drops any residual
    /// values). A never-grown (capacity 0) buffer isn't worth pooling; the list
    /// is size-capped so it can't retain memory without bound.
    #[inline]
    fn recycle_value_vec(&mut self, mut v: Vec<Value>) {
        if v.capacity() == 0 || self.value_vec_pool.len() >= Self::VALUE_VEC_POOL_CAP {
            return;
        }
        v.clear();
        self.value_vec_pool.push(v);
    }

    /// Reclaim a synchronously-finished frame WHOLE into the frame pool: every
    /// value-bearing field is cleared (the pool must never extend a value's
    /// lifetime — same discipline as the cell pool), while the stack / locals /
    /// cells / args buffers keep their capacity for the next call. Only called
    /// on `Return`/`Throw` exits — a suspended frame keeps its box (it rides
    /// inside the `Suspension`/generator state).
    #[inline]
    fn recycle_frame(&mut self, mut frame: Box<Frame>) {
        // Only the registers this function addresses can be live: a pooled
        // frame's surplus (the rest of the register window, see
        // `run_reg_frame`) is `undefined` already and is not walked.
        let (used, reg_tier) = {
            let p = frame.func.proto.get();
            match &p.reg {
                Some(r) => ((r.num_regs as usize).max(p.num_locals as usize), true),
                None => (p.num_locals as usize, false),
            }
        };
        // A frame that entered lean and was not called from the register
        // loop (`Vm::lean_frame`): `new.target` is the one thing more it
        // may hold.
        if frame.lean != 0 {
            clear_value_slot(&mut frame.new_target);
            return self.recycle_lean_frame(frame, used);
        }
        let pool_len = if reg_tier {
            self.frame_pool.len()
        } else {
            self.stack_frame_pool.len()
        };
        if pool_len >= Self::VALUE_VEC_POOL_CAP {
            // Over cap: fall back to recycling the inner buffers individually.
            let stack = std::mem::take(&mut frame.stack);
            let locals = std::mem::take(&mut frame.locals);
            let args = std::mem::take(&mut frame.args);
            self.recycle_value_vec(stack);
            self.recycle_value_vec(locals);
            self.recycle_value_vec(args);
            for cell in frame.cells.drain(..) {
                self.recycle_cell(cell);
            }
            return;
        }
        frame.stack.clear();
        // The register file is cleared IN PLACE and keeps its length: a slot
        // that already holds `undefined` (most of them at return) costs a
        // tag test instead of a drop-glue call, and the next activation of
        // a function with the same register count skips the refill
        // entirely (`init_frame` resizes only on a length change). Nothing
        // else differs from `clear()`: no value outlives the return.
        frame.func = self.dummy_bf.clone();
        debug_assert!(frame
            .locals
            .iter()
            .skip(used)
            .all(|v| matches!(v, Value::Undefined)));
        let live = used.min(frame.locals.len());
        scrub_registers(&mut frame.locals[..live]);
        if !frame.cells.is_empty() {
            self.release_frame_cells(&mut frame);
        }
        // Clears guarded by "already clear": each unconditional `= Undefined`
        // / `= None` was an out-of-line drop-glue call per field per return,
        // for fields that are `undefined`/`None` on the vast majority of
        // frames (a plain call with no `this`, no throw, no finally).
        clear_value_slot(&mut frame.this);
        clear_value_slot(&mut frame.new_target);
        frame.handlers.clear();
        if frame.pending_completion.is_some() {
            frame.pending_completion = None;
        }
        frame.finally_parks.clear();
        if frame.pending_throw.is_some() {
            frame.pending_throw = None;
        }
        if frame.pending_return.is_some() {
            frame.pending_return = None;
        }
        frame.unwind_pos = None;
        frame.args.clear();
        if frame.func_obj.is_some() {
            frame.func_obj = None;
        }
        frame.dispose_scopes.clear();
        clear_value_slot(&mut frame.completion);
        frame.enumerators.clear();
        frame.with_scope.clear();
        frame.trace_token = None;
        frame.skip_delegation_throw = false;
        if frame.eval_vars.is_some() {
            frame.eval_vars = None;
        }
        if frame.priv_env.is_some() {
            frame.priv_env = None;
        }
        if reg_tier {
            self.frame_pool.push(frame);
        } else {
            self.stack_frame_pool.push(frame);
        }
    }

    /// [`Vm::recycle_frame`] for a frame the register loop entered on its
    /// lean path (`Frame::lean`): only the registers, the function, `this`
    /// and the trace token were set, and the code could reach nothing else
    /// but what its class names.
    #[inline]
    fn recycle_lean_frame(&mut self, mut frame: Box<Frame>, used: usize) {
        if frame.lean >= crate::reg::LEAN_FRAME {
            if frame.lean == crate::reg::LEAN_CELLS {
                self.release_lean_cells(&mut frame);
            }
            // Those parts are nearly always empty again by the time the
            // code leaves: asked here, so that only one that holds
            // something costs a call.
            if !(frame.args.is_empty()
                && frame.handlers.is_empty()
                && frame.pending_completion.is_none()
                && frame.finally_parks.is_empty()
                && frame.enumerators.is_empty())
            {
                clear_lean_frame_parts(&mut frame);
            }
        }
        debug_assert!(frame.lean != 0 && frame.stack.is_empty() && frame.cells.is_empty());
        debug_assert!(matches!(frame.new_target, Value::Undefined));
        debug_assert!(frame.handlers.is_empty() && frame.pending_completion.is_none());
        debug_assert!(frame.finally_parks.is_empty() && frame.pending_throw.is_none());
        debug_assert!(frame.pending_return.is_none() && frame.args.is_empty());
        debug_assert!(frame.func_obj.is_none() && frame.dispose_scopes.is_empty());
        debug_assert!(matches!(frame.completion, Value::Undefined));
        debug_assert!(frame.enumerators.is_empty() && frame.with_scope.is_empty());
        debug_assert!(!frame.skip_delegation_throw && frame.eval_vars.is_none());
        debug_assert!(frame.priv_env.is_none());
        // The registers are left as they are (see `Frame::stale`).
        frame.stale = frame.stale.max(used as u16);
        // So is the function: whatever takes the frame next sets its own
        // (and `Vm::clear_pooled_stale` lets go of it at a collection).
        // `this` is an object or `undefined` nearly always: neither owns a
        // count, so it is overwritten without the drop glue.
        if frame.this.may_be_counted() {
            Value::clear(&mut frame.this);
        } else {
            std::mem::forget(std::mem::replace(&mut frame.this, Value::Undefined));
        }
        frame.unwind_pos = None;
        frame.trace_token = None;
        frame.lean = 0;
        // A lean frame came out of this pool, and the pool's cap exceeds
        // any call depth, so there is room.
        self.frame_pool.push(frame);
    }

    /// The lean exit's half of [`crate::reg::LEAN_CELLS`].
    #[inline(never)]
    fn release_lean_cells(&mut self, frame: &mut Frame) {
        self.release_frame_cells(frame);
    }

    /// Clear what lean calls left in the pooled frames (`Frame::stale`,
    /// and the function they ran). The pool is not traced, so an object
    /// only a stale register refers to is reclaimed; the collector calls
    /// this first, so no frame taken from the pool afterwards can hand such
    /// a handle to the tracer.
    pub(crate) fn clear_pooled_stale(&mut self) {
        for f in &mut self.frame_pool {
            clear_stale(f);
            if !Rc::ptr_eq(&f.func, &self.dummy_bf) {
                f.func = self.dummy_bf.clone();
            }
        }
    }

    /// A frame's binding cells: only the leading slots up to the last live
    /// cell (`cells_live`); a localized index among them gets the shared
    /// never-read placeholder.
    #[inline]
    fn push_frame_cells(&mut self, f: &mut Frame, proto: &crate::bytecode::FuncProto) {
        for i in 0..proto.cells_live as usize {
            let c = if proto.localized.get(i).copied().unwrap_or(false) {
                self.dummy_cell.clone()
            } else {
                self.take_cell(Value::Undefined)
            };
            f.cells.push(c);
        }
    }

    /// What the lean entry does besides binding the arguments
    /// (`RegProto::entry_work`): reset the registers the code may read
    /// before writing them (`Frame::stale`), and for a
    /// [`crate::reg::LEAN_CELLS`] function give the frame its cells, as the
    /// ordinary entry does (`Vm::init_frame`).
    #[inline(never)]
    fn lean_entry_work(&mut self, f: &mut Frame, proto: &crate::bytecode::FuncProto) {
        let Some(creg) = proto.reg.as_deref() else {
            return;
        };
        if creg.entry_init != 0 {
            clear_entry(&mut f.locals, creg.entry_init, creg.entry_mask);
        }
        if creg.lean == crate::reg::LEAN_CELLS {
            self.push_frame_cells(f, proto);
        }
    }

    /// Give a leaving frame's cells back to the pool (those nothing else
    /// holds; see [`Vm::recycle_cell`]).
    #[inline]
    fn release_frame_cells(&mut self, frame: &mut Frame) {
        for cell in frame.cells.drain(..) {
            // A localized binding's slot is the shared placeholder (see
            // `init_frame`): never poolable (its count is never 1), so
            // skip the pool probe — this was one out-of-line call per
            // cell per return, on every call of a function with
            // localized bindings.
            if !Rc::ptr_eq(&cell, &self.dummy_cell) {
                self.recycle_cell(cell);
            }
        }
    }

    /// Pull a binding cell holding `v` from the pool, or allocate a fresh one.
    pub(crate) fn take_cell(&mut self, v: Value) -> Rc<RefCell<Value>> {
        match self.cell_pool.pop() {
            Some(c) => {
                Value::put(&mut c.borrow_mut(), v);
                c
            }
            None => Rc::new(RefCell::new(v)),
        }
    }

    /// Return a cell to the pool — ONLY when nothing else can ever see it
    /// (`strong_count == 1`; a cell captured by a closure, upvalue chain,
    /// mapped-arguments alias, or module link stays out). Cleared on the way
    /// in so the pool never extends a value's lifetime.
    pub(crate) fn recycle_cell(&mut self, c: Rc<RefCell<Value>>) {
        if Rc::strong_count(&c) == 1 && self.cell_pool.len() < Self::VALUE_VEC_POOL_CAP {
            Value::put(&mut c.borrow_mut(), Value::Undefined);
            self.cell_pool.push(c);
        }
    }

    /// The lean entry (`RegProto::lean`) for a call that starts its own
    /// activation of the register loop: a callback from a native function,
    /// an accessor, `new`, `Function.prototype.call`. As where the loop
    /// enters a callee itself, a pooled frame is given only the arguments
    /// (bound straight to the parameter registers when the function allows
    /// it, with the skipped argument loads charged to the budget here) and
    /// its class (and its cells, `LEAN_CELLS`); the caller sets `this`,
    /// `new.target` and the function.
    /// `None` when the function, the budget or an empty pool wants the
    /// ordinary entry.
    #[inline]
    fn lean_frame(&mut self, bf: &Rc<BytecodeFunction>, args: &[Value]) -> Option<Box<Frame>> {
        let creg = bf.proto.get().reg.as_ref()?;
        if creg.lean == crate::reg::LEAN_NONE
            || !bf.captured_with.is_empty()
            || bf.captured_priv_env.is_some()
            || self.frame_pool.is_empty()
        {
            return None;
        }
        let direct = creg.direct_args.as_deref();
        if let (Some(budget), Some(_)) = (self.op_budget.as_mut(), direct) {
            let units = u64::from(creg.direct_units);
            if *budget < units {
                return None;
            }
            *budget -= units;
        }
        let mut f = self.frame_pool.pop()?;
        if f.locals.len() < REG_WINDOW {
            f.locals.resize(REG_WINDOW, Value::Undefined);
        }
        if creg.entry_work {
            self.lean_entry_work(&mut f, bf.proto.get());
        }
        match direct {
            Some(dsts) => {
                for (dst, v) in dsts.iter().zip(args) {
                    Value::put(&mut f.locals[*dst as usize & (REG_WINDOW - 1)], v.clone());
                }
                if args.len() < dsts.len() {
                    clear_missing_args(&mut f.locals, &dsts[args.len()..]);
                }
                f.ip = dsts.len();
            }
            None => {
                f.args.extend_from_slice(args);
                f.ip = 0;
            }
        }
        f.lean = creg.lean;
        Some(f)
    }

    pub fn make_frame(
        &mut self,
        bf: Rc<BytecodeFunction>,
        this: Value,
        args: &[Value],
        new_target: Value,
    ) -> Box<Frame> {
        let mut args_buf = self.take_value_vec();
        args_buf.extend_from_slice(args);
        self.make_frame_owned(bf, this, args_buf, new_target)
    }

    /// As [`Vm::make_frame`], but adopts an already-owned argument buffer
    /// (the interpreter's pooled call-op buffer) as `frame.args` directly,
    /// skipping the copy.
    ///
    /// The frame itself comes from the frame pool when one is available: a
    /// recycled frame arrives scrubbed (see [`Vm::recycle_frame`]) with its
    /// four buffers' capacities intact, so this only re-initializes fields in
    /// place — no buffer pool round-trips, no ~400-byte struct move.
    pub fn make_frame_owned(
        &mut self,
        bf: Rc<BytecodeFunction>,
        this: Value,
        args: Vec<Value>,
        new_target: Value,
    ) -> Box<Frame> {
        let mut f = self.take_frame(bf.proto.get().reg.is_some());
        self.init_frame(&mut f, bf, this, new_target);
        let old_args = std::mem::replace(&mut f.args, args);
        self.recycle_value_vec(old_args);
        f
    }

    /// Pop a scrubbed frame from the pool, or allocate a fresh (equally blank)
    /// one. Every field of a pooled frame was reset by [`Vm::recycle_frame`].
    #[inline]
    fn take_frame(&mut self, reg_tier: bool) -> Box<Frame> {
        let pooled = if reg_tier {
            self.frame_pool.pop()
        } else {
            self.stack_frame_pool.pop()
        };
        match pooled {
            Some(mut f) => {
                clear_stale(&mut f);
                f
            }
            None => Box::new(Frame {
                func: self.dummy_bf.clone(),
                ip: 0,
                stack: Vec::with_capacity(8),
                locals: Vec::new(),
                cells: Vec::new(),
                this: Value::Undefined,
                new_target: Value::Undefined,
                handlers: Vec::new(),
                pending_completion: None,
                finally_parks: Vec::new(),
                pending_throw: None,
                unwind_pos: None,
                pending_return: None,
                args: Vec::new(),
                func_obj: None,
                dispose_scopes: Vec::new(),
                completion: Value::Undefined,
                enumerators: Vec::new(),
                with_scope: Vec::new(),
                trace_token: None,
                skip_delegation_throw: false,
                lean: 0,
                ret_dst: 0,
                stale: 0,
                caller: None,
                eval_vars: None,
                priv_env: None,
            }),
        }
    }

    /// Initialize a blank (fresh or pool-scrubbed) frame's per-call fields in
    /// place. The caller provides `args` separately (either an owned buffer
    /// swapped in, or values moved straight off its operand stack).
    #[inline]
    fn init_frame(
        &mut self,
        f: &mut Frame,
        bf: Rc<BytecodeFunction>,
        this: Value,
        new_target: Value,
    ) {
        f.ip = 0;
        let proto = bf.proto.get();
        self.push_frame_cells(f, proto);
        // One register-file fill: a register-tier function sizes straight to
        // its full register count here (`run_reg_frame`'s resize is then a
        // no-op) instead of two extend passes per call.
        match &proto.reg {
            // Register tier: grow-only. A pooled frame that last served a
            // larger function keeps its longer register file (the surplus
            // slots are `undefined` and never addressed — every register
            // index is bounded by the function's own count), so alternating
            // calls of differently sized helpers stop resizing per call.
            // Register-tier frames never suspend, so no surplus is ever
            // serialized.
            Some(r) => {
                let regs = (r.num_regs as usize).max(proto.num_locals as usize);
                if f.locals.len() < regs {
                    f.locals.resize(regs, Value::Undefined);
                }
            }
            // Stack tier (generators and async functions live here and DO
            // suspend): exact size, so a snapshot of a suspended frame is
            // independent of the pool's history.
            None => {
                let n = proto.num_locals as usize;
                if f.locals.len() != n {
                    f.locals.resize(n, Value::Undefined);
                }
            }
        }
        // A closure created inside `with (o) { … }` carries the with-object
        // chain; seed the frame's with-scope stack with it so the body's
        // dynamic name ops resolve against it (under any with the body enters).
        f.with_scope.extend_from_slice(&bf.captured_with);
        if bf.captured_priv_env.is_some() || f.priv_env.is_some() {
            f.priv_env = bf.captured_priv_env.clone();
        }
        f.func = bf;
        // A recycled frame holds `undefined` in both; skip the drop glue
        // call the plain assignment would make for that no-op drop.
        set_value_slot(&mut f.this, this);
        set_value_slot(&mut f.new_target, new_target);
    }

    // =====================================================================
    // Construct
    // =====================================================================

    pub fn construct(
        &mut self,
        ctor: &Value,
        args: &[Value],
        new_target: &Value,
    ) -> Result<Value, Value> {
        let cobj = match ctor {
            // A constructable Proxy ([[Construct]] forwards to the construct
            // trap) — checked first, since a callable proxy now reports
            // `is_callable` and must not fall into the ordinary path.
            Value::Object(o) if matches!(o.borrow().internal, Internal::Proxy(_)) => {
                if !self.is_constructor(ctor) {
                    return Err(self.throw_type("not a constructor"));
                }
                return self.proxy_construct(&o.clone(), args, new_target.clone());
            }
            Value::Object(o) if o.borrow().is_callable() => *o,
            _ => return Err(self.throw_type("not a constructor")),
        };
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            self.call_depth -= 1;
            return Err(self.throw_range("Maximum call stack size exceeded"));
        }
        let host = self.at_host_level();
        // Generic path: the caller may hold handles in Rust locals.
        self.gc_block += 1;
        let r = self.construct_inner(&cobj, args, new_target);
        self.gc_block -= 1;
        self.call_depth -= 1;
        if host {
            match &r {
                Ok(v) | Err(v) => self.pin_for_host(v),
            }
        }
        r
    }

    fn construct_inner(
        &mut self,
        cobj: &JsObject,
        args: &[Value],
        new_target: &Value,
    ) -> Result<Value, Value> {
        enum Disp {
            Native(NativeFn),
            Bytecode(Rc<BytecodeFunction>),
            Bound(JsObject, Vec<Value>),
            NotCtor,
        }
        let disp = {
            let b = cobj.borrow();
            match b.as_function() {
                Some(FunctionInner::Native(nf)) => match &nf.construct {
                    Some(c) => Disp::Native(c.clone()),
                    None => Disp::NotCtor,
                },
                Some(FunctionInner::Bytecode(bf)) => {
                    if bf.proto.kind.is_async()
                        || bf.proto.kind.is_generator()
                        || bf.proto.kind.is_arrow()
                        || bf.proto.kind.is_method()
                    {
                        // Methods and accessors are not constructors
                        // (no [[Construct]]).
                        Disp::NotCtor
                    } else {
                        Disp::Bytecode(bf.clone())
                    }
                }
                Some(FunctionInner::Bound(bound)) => {
                    Disp::Bound(bound.target, bound.bound_args.clone())
                }
                None => Disp::NotCtor,
            }
        };
        match disp {
            Disp::NotCtor => {
                let name = self.get_prop(&Value::Object(*cobj), &PropertyKey::str("name"))?;
                let n = self.to_string_lossy(&name);
                Err(self.throw_type(&format!("{n} is not a constructor")))
            }
            Disp::Native(c) => {
                // Stash new.target for hooks that need it (the abstract
                // `Iterator` constructor, and builtins that must read
                // `new.target.prototype` at their spec-mandated point);
                // overwritten per native construct. A builtin that `take()`s
                // the stash has done GetPrototypeFromConstructor itself, so
                // the post-hoc fix below must not read `prototype` again.
                self.native_new_target = Some(new_target.clone());
                let r = c(self, Value::Undefined, args);
                let proto_handled = self.native_new_target.is_none();
                self.native_new_target = None;
                let r = r?;
                if proto_handled {
                    return Ok(r);
                }
                // GetPrototypeFromConstructor: when constructed via a different
                // new.target (a subclass `super()` or Reflect.construct), the
                // fresh instance's [[Prototype]] comes from new_target.prototype
                // (falling back to the intrinsic default the builtin installed).
                // Results that merely echo an argument (`new Object(existing)`)
                // and proxies (no own [[Prototype]]) are left untouched.
                if !new_target.same_obj(cobj) {
                    if let Value::Object(res) = &r {
                        let echoes_arg = args.iter().any(|a| a.same_obj(res));
                        let is_proxy = matches!(res.borrow().internal, Internal::Proxy(_));
                        if !echoes_arg && !is_proxy && matches!(new_target, Value::Object(_)) {
                            let p = self.get_prop(new_target, &PropertyKey::str("prototype"))?;
                            if let Value::Object(po) = p {
                                res.borrow_mut().set_proto(Some(po));
                            }
                        }
                    }
                }
                Ok(r)
            }
            Disp::Bound(target, bargs) => {
                let mut all = bargs;
                all.extend_from_slice(args);
                let nt = if new_target.same_obj(cobj) {
                    Value::Object(target)
                } else {
                    new_target.clone()
                };
                self.construct(&Value::Object(target), &all, &nt)
            }
            Disp::Bytecode(bf) => {
                // A derived-class constructor gets NO pre-created `this`: its
                // `%this` cell stays in TDZ until `super()` constructs the
                // instance (which is what gives `class A extends Array` a real
                // exotic array). The derived-constructor completion rules apply
                // HERE, at frame exit, so `finally` blocks (which may call
                // super()) have already run: an object return passes through;
                // undefined yields the bound `this` (ReferenceError when
                // super() never ran); any other primitive is a TypeError. The
                // `%this` cell is STABLE (same `Rc` for the whole call), so
                // watching it across run_frame is sound.
                if bf.proto.kind == FuncKind::DerivedCtor {
                    let this_cell = bf.proto.this_cell;
                    let frame = self.make_frame(bf, Value::Uninitialized, args, new_target.clone());
                    let watched = this_cell.map(|i| frame.cells[i as usize].clone());
                    return match self.run_frame(frame) {
                        Flow::Return(v) => match v {
                            Value::Object(_) => Ok(v),
                            Value::Undefined => {
                                let t = watched
                                    .map(|c| c.borrow().clone())
                                    .unwrap_or(Value::Uninitialized);
                                if matches!(t, Value::Uninitialized) {
                                    Err(self.throw_reference(
                                        "Must call super constructor in derived class before returning from derived constructor",
                                    ))
                                } else {
                                    Ok(t)
                                }
                            }
                            _ => Err(self.throw_type(
                                "Derived constructors may only return object or undefined",
                            )),
                        },
                        Flow::Throw(e) => Err(e),
                        Flow::Suspend(_) => Err(self.throw_type("internal: constructor suspended")),
                    };
                }
                // Create `this` with prototype from new_target.prototype.
                let nt_obj = match new_target {
                    Value::Object(o) => *o,
                    _ => *cobj,
                };
                // A function's own `prototype` data property is read where
                // it lies; anything else (an accessor, a proxy, a function
                // without one) is the general lookup's.
                let own = {
                    let b = nt_obj.borrow();
                    match &b.internal {
                        Internal::Function(_) => b
                            .own_get(&crate::value::StrKeyRef("prototype"))
                            .and_then(|p| p.value().cloned()),
                        _ => None,
                    }
                };
                let proto_val = match own {
                    Some(v) => v,
                    None => {
                        self.get_prop(&Value::Object(nt_obj), &PropertyKey::str("prototype"))?
                    }
                };
                let proto = match proto_val {
                    Value::Object(o) => Some(o),
                    // GetPrototypeFromConstructor step 4: a non-object
                    // `prototype` falls back to the intrinsic default — but
                    // only after GetFunctionRealm(constructor), which throws
                    // if new.target is a revoked proxy.
                    _ => {
                        self.get_function_realm_check(&Value::Object(nt_obj))?;
                        Some(self.realm.object_proto)
                    }
                };
                let this_obj = self.alloc_ordinary(proto);
                let this = Value::Object(this_obj);
                let frame = match self.lean_frame(&bf, args) {
                    Some(mut frame) => {
                        set_value_slot(&mut frame.this, this.clone());
                        set_value_slot(&mut frame.new_target, new_target.clone());
                        frame.func = bf;
                        frame
                    }
                    None => self.make_frame(bf, this.clone(), args, new_target.clone()),
                };
                match self.run_frame(frame) {
                    Flow::Return(v) => {
                        if matches!(v, Value::Object(_)) {
                            Ok(v)
                        } else {
                            Ok(this)
                        }
                    }
                    Flow::Throw(e) => Err(e),
                    Flow::Suspend(_) => Err(self.throw_type("internal: constructor suspended")),
                }
            }
        }
    }

    // =====================================================================
    // The interpreter loop
    // =====================================================================

    /// Run a frame to completion (or suspension): the register tier when the
    /// proto carries a register program and per-op accounting is off, the
    /// stack interpreter otherwise. Every execution entry point (calls,
    /// [[Construct]], accessors, module/script evaluation, generator and
    /// async resumption) funnels through here, so the two tiers can never be
    /// entered inconsistently. Resumed generator/async frames always take the
    /// stack path by construction: their protos contain suspension ops, which
    /// decline register translation.
    /// Run a frame to completion or suspension, with collection BLOCKED for
    /// its whole dynamic extent. This is the entry for every caller that may
    /// hold object handles in Rust locals (natives, interpreter helpers,
    /// generator/async drivers); the audited collectable paths use
    /// `run_frame_gc`.
    pub fn run_frame(&mut self, frame: Box<Frame>) -> Flow {
        self.gc_block += 1;
        let flow = self.run_frame_gc(frame);
        self.gc_block -= 1;
        flow
    }

    /// Run a frame without blocking collection. The caller guarantees that
    /// every object handle it (and everything above it on the Rust stack,
    /// short of an enclosing block) holds is visible to the collector:
    /// parked frames, `gc_temp_roots`, or VM state.
    #[inline(always)]
    pub(crate) fn run_frame_gc(&mut self, frame: Box<Frame>) -> Flow {
        self.gc_running_frames += 1;
        if self.gc_due.get() && self.gc_block == 0 {
            self.gc_safepoint(&frame);
        }
        let flow = self.run_frame_tiered(frame);
        self.gc_running_frames -= 1;
        flow
    }

    #[inline(always)]
    fn run_frame_tiered(&mut self, frame: Box<Frame>) -> Flow {
        let proto = frame.func.proto.clone();
        let flow = if let Some(reg) = &proto.reg {
            // Budgeted runs (the production op budget, the conformance
            // runner, untrusted eval) stay on the register tier too:
            // `RegProto::costs` charges each register op its EXACT
            // stack-op units, so the budget drains — and exhausts —
            // identically on both tiers (gated by the budget-sweep
            // differential in tests/reg.rs). The kernel tiers still decline
            // under a budget. The debug-assert documents the resumed-frame
            // invariant.
            debug_assert!(
                frame.pending_return.is_none()
                    && (frame.ip <= reg.direct_args.as_ref().map_or(0, |d| d.len())
                        && frame.pending_throw.is_none()
                        || matches!(
                            reg.code.get(frame.ip.wrapping_sub(1)),
                            Some(crate::reg::ROp::Await { .. })
                        ))
            );
            self.run_reg_frame(frame)
        } else {
            self.run_stack_frame(frame)
        };
        // A throw unwinding out of this activation records it on the error's
        // `.stack`, so an uncaught error carries a real stack trace. Success
        // pays only the `proto` Rc clone above. The tier stashed the throw's
        // source position in `throw_pos` on its way out; taking it here keeps
        // it from leaking into an outer frame's record (an outer frame that
        // misses its own set degrades to the definition-site fallback).
        if let Flow::Throw(e) = &flow {
            let pos = self.throw_pos.take();
            self.record_unwind_frame(e, &proto, pos);
        }
        flow
    }

    fn run_stack_frame(&mut self, mut frame: Box<Frame>) -> Flow {
        // Recycle this frame whole into the frame pool, then return the
        // (already-owned) outcome. Used only on synchronous Return/Throw exits;
        // the Suspend paths move the whole frame (buffers included) into the
        // Suspension/generator state, so they must NOT recycle here.
        macro_rules! done {
            ($flow:expr) => {{
                let outcome = $flow;
                self.recycle_frame(frame);
                return outcome;
            }};
        }
        // The frame's compiled function is fixed for its whole lifetime; clone
        // the `Rc` once so the per-op fetch borrows from this local rather than
        // re-deriving it (and so it doesn't alias the `&mut frame` step needs).
        let proto = frame.func.proto.clone();
        let mut interrupt_poll: u32 = 0;
        // Injected resume completions are handled ONCE here, before the loop,
        // rather than re-checked on every iteration. `pending_throw` /
        // `pending_return` are set only by `resume_frame_throw` /
        // `resume_frame_return` immediately before `run_frame` (see `promise.rs`)
        // — a generator `.return(v)` or an awaited rejection delivered at resume.
        // Nothing inside the loop ever sets them, so once taken here they stay
        // `None` for the rest of the frame; this lifts two per-op `Option::take`s
        // off the hot path. A resolved `Jump` just positions `frame.ip` and falls
        // into the loop. (Phase 1, docs/interpreter-optimization.md.)
        if let Some(e) = frame.pending_throw.take() {
            // An injected rejection is delivered "at" the suspension point:
            // `frame.ip` already points past the Await/Yield op, so the op
            // before it is where this frame observes the throw.
            let resume_at = frame.ip.saturating_sub(1);
            Self::park_unwind_pos(&mut frame, proto.pos_at(resume_at));
            match self.do_completion(&mut frame, Completion::Throw(e)) {
                Ok(Ctl::Jump(t)) => frame.ip = t,
                Ok(Ctl::Return(v)) => done!(Flow::Return(v)),
                Ok(_) => unreachable!("throw completion yields jump or return"),
                Err(e) => {
                    self.throw_pos = frame.unwind_pos.take().or_else(|| proto.pos_at(resume_at));
                    done!(Flow::Throw(e))
                }
            }
        } else if let Some(v) = frame.pending_return.take() {
            // Injected `.return(v)` on a suspended generator: dispatch a Return
            // completion so enclosing `finally` blocks run before the frame ends
            // (a `yield` in a finally re-suspends as a normal yield in the loop).
            let resume_at = frame.ip.saturating_sub(1);
            match self.do_completion(&mut frame, Completion::Return(v)) {
                Ok(Ctl::Jump(t)) => frame.ip = t,
                Ok(Ctl::Return(rv)) => done!(Flow::Return(rv)),
                Ok(_) => unreachable!("return completion yields jump or return"),
                Err(e) => match self.do_completion(&mut frame, Completion::Throw(e)) {
                    Ok(Ctl::Jump(t)) => frame.ip = t,
                    Ok(Ctl::Return(rv)) => done!(Flow::Return(rv)),
                    Ok(_) => unreachable!(),
                    Err(e) => {
                        self.throw_pos = proto.pos_at(resume_at);
                        done!(Flow::Throw(e))
                    }
                },
            }
        }
        // Budget/interrupt accounting hoisted to ONE register-friendly bool: in
        // the common case (no op budget, no interrupt flag — every production
        // run) the per-op cost is a single predicted-not-taken branch instead
        // of two `Option` loads through `self`. Sampled once per frame entry;
        // both are only ever installed BEFORE execution starts (the conformance
        // runner, untrusted eval), never from inside a running frame, so no
        // frame can miss a budget that applies to it. The interrupt latch below
        // zeroes the budget of an already-`counting` frame, and every frame
        // entered afterwards re-samples.
        // Dispatch a throw raised in this frame through its handler stack.
        macro_rules! throw_in_frame {
            ($e:expr, $ip:expr) => {{
                let ip: usize = $ip;
                let e: Value = $e;
                // Remember where THIS throw originated before dispatching
                // it through the handler stack: a `finally` (e.g. the
                // iterator-close protocol of every `for-of`) parks the
                // completion and re-raises it from `EndFinally`, and the
                // frame must stay attributed to the original site. A
                // re-raise arrives here with the position already parked.
                // (A cold helper: this loop's native frame size bounds JS
                // recursion depth.)
                Self::park_unwind_pos(&mut frame, proto.pos_at(ip));
                match self.do_completion(&mut frame, Completion::Throw(e)) {
                    Ok(Ctl::Jump(t)) => {
                        frame.ip = t;
                        continue;
                    }
                    Ok(Ctl::Return(v)) => done!(Flow::Return(v)),
                    Ok(_) => unreachable!("throw completion yields jump or return"),
                    Err(e) => {
                        // Unhandled: attribute the frame to the original
                        // throw site (parked above, possibly several
                        // finalizers ago), falling back to the op at `ip`.
                        self.throw_pos = frame.unwind_pos.take().or_else(|| proto.pos_at(ip));
                        done!(Flow::Throw(e))
                    }
                }
            }};
        }
        let counting = self.op_budget.is_some() || self.interrupt.is_some();
        loop {
            if counting {
                if let Some(budget) = self.op_budget.as_mut() {
                    if *budget == 0 {
                        // Uncatchable so execution is guaranteed to terminate.
                        self.throw_pos = proto.pos_at(frame.ip);
                        done!(Flow::Throw(self.throw_range("execution budget exceeded")));
                    }
                    *budget -= 1;
                }
                // Cooperative cancellation: poll the interrupt flag every 256
                // ops to keep the atomic load off the hot per-op path while
                // still reacting promptly even when individual ops are expensive
                // (e.g. O(n) string concatenation in a loop). Once observed,
                // latch it by zeroing the op budget so a JS `try/catch` around
                // the slow loop can't resume execution — guaranteeing a prompt,
                // terminating unwind.
                if self.interrupt.is_some() {
                    interrupt_poll = interrupt_poll.wrapping_add(1);
                    if interrupt_poll & 0xFF == 0 {
                        if let Some(flag) = &self.interrupt {
                            if flag.load(std::sync::atomic::Ordering::Relaxed) {
                                self.op_budget = Some(0);
                                self.throw_pos = proto.pos_at(frame.ip);
                                done!(Flow::Throw(self.throw_range("execution interrupted")));
                            }
                        }
                    }
                }
            }
            let ip = frame.ip;
            if ip >= proto.code.len() {
                done!(Flow::Return(Value::Undefined));
            }
            frame.ip = ip + 1;
            // Phase-0 dynamic opcode-frequency instrumentation. Compiled out
            // entirely in the default build (the `op-histogram` feature is OFF
            // by default), so the shipping interpreter loop is byte-identical;
            // see `opstats.rs` and `docs/interpreter-optimization.md` §Phase 0.
            #[cfg(feature = "op-histogram")]
            crate::opstats::record(&proto.code[ip]);
            // Dispatch on a borrow of the instruction. `proto` is a clone of the
            // frame's (immutable) `FuncProto` Rc taken once per frame, so the
            // borrow is independent of `frame` and costs no per-op `Op::clone`
            // (previously ~5% of a call-heavy run's instructions).
            match self.step(&mut frame, &proto.code[ip]) {
                Ok(Ctl::Next) => continue,
                Ok(Ctl::Jump(target)) => {
                    frame.ip = target;
                    // Loop back-edge: a safepoint.
                    if target <= ip && self.gc_due.get() && self.gc_block == 0 {
                        self.gc_safepoint(&frame);
                    }
                    continue;
                }
                Ok(Ctl::Call(callee)) => {
                    let token = callee.trace_token;
                    let flow = self.run_callee_parked(&mut frame, callee);
                    self.call_depth -= 1;
                    match flow {
                        Flow::Return(v) => {
                            self.trace_exit(token, false);
                            frame.stack.push(v);
                            continue;
                        }
                        Flow::Throw(e) => {
                            self.trace_exit(token, true);
                            throw_in_frame!(e, ip);
                        }
                        Flow::Suspend(_) => {
                            let e = self.throw_type("internal: sync function suspended");
                            throw_in_frame!(e, ip);
                        }
                    }
                }
                Ok(Ctl::Return(v)) => {
                    // Module linker hook: snapshot this frame's final cells when it
                    // is the module body being evaluated (matched by proto pointer).
                    if let Some(p) = &self.module_capture_proto {
                        if Rc::ptr_eq(&proto, p) {
                            self.module_capture = Some(frame.cells.clone());
                        }
                    }
                    done!(Flow::Return(v));
                }
                Ok(Ctl::Await(v)) => {
                    return Flow::Suspend(Suspension {
                        frame,
                        kind: SuspendKind::Await(v),
                    })
                }
                Ok(Ctl::Yield(v)) => {
                    return Flow::Suspend(Suspension {
                        frame,
                        kind: SuspendKind::Yield(v),
                    })
                }
                Ok(Ctl::YieldStar(v)) => {
                    return Flow::Suspend(Suspension {
                        frame,
                        kind: SuspendKind::YieldStar(v),
                    })
                }
                Ok(Ctl::GeneratorStart) => {
                    return Flow::Suspend(Suspension {
                        frame,
                        kind: SuspendKind::GeneratorStart,
                    })
                }
                Err(e) => throw_in_frame!(e, ip),
            }
        }
    }

    /// Drive a non-local completion (`return`/`break`/`continue`/throw) through
    /// the handler stack, running each enclosing `finally` it crosses. Pops
    /// handlers down to the completion's boundary (0 for return/throw; the target
    /// loop's handler depth for break/continue):
    /// - a `throw` that meets a handler with a `catch` jumps into the catch;
    /// - any handler with a `finally` parks the completion and jumps into the
    ///   finalizer (whose `EndFinally` resumes this dispatch);
    /// - once no more crossing handlers remain, the action is performed
    ///   (`Ctl::Return` / re-`throw` as `Err` / `Ctl::Jump` to the loop target).
    ///
    /// PerformEval (spec 19.2.1.1) for a direct call to %eval%: compile the
    /// source against the call site's scope snapshot, run the spec's
    /// EvalDeclarationInstantiation checks (the sloppy `var arguments`
    /// SyntaxError in function scopes; var-shadows-lexical), instantiate
    /// escaping sloppy vars on the global / the caller frame's eval-vars
    /// object, and execute the body with the caller's `this`, `new.target`,
    /// [[HomeObject]], and with-scope chain. Visible caller bindings become
    /// the body's upvalues, wired to the caller frame's LIVE cells.
    fn perform_direct_eval(
        &mut self,
        frame: &mut Frame,
        scope: u32,
        args: Vec<Value>,
    ) -> Result<Value, Value> {
        let arg0 = args.first().cloned().unwrap_or(Value::Undefined);
        let src = match &arg0 {
            Value::String(s) => s.as_str().to_string(),
            _ => return Ok(arg0), // non-string eval returns its argument
        };
        let desc = frame
            .func
            .proto
            .eval_scopes
            .get(scope as usize)
            .cloned()
            .ok_or_else(|| self.throw_type("internal: missing eval scope"))?;
        let compiled = match crate::compiler::compile_direct_eval(&src, &desc) {
            Ok(c) => c,
            Err(msg) => return Err(self.throw_syntax(msg.trim_start_matches("SyntaxError: "))),
        };
        // EvalDeclarationInstantiation for the sloppy escaping vars.
        if !compiled.strict {
            for name in &compiled.var_names {
                if name == "arguments" && desc.arguments_param_scope {
                    return Err(self.throw_syntax(
                        "Unexpected eval or arguments in eval code within a function",
                    ));
                }
                if let Some(b) = desc.bindings.iter().find(|b| &b.name == name) {
                    // Only bindings in the eval caller's OWN variable-scope
                    // chain participate in EvalDeclarationInstantiation: a
                    // lexical one collides, a var/param one absorbs the
                    // declaration (writes hit the live cell). A same-named
                    // binding in an enclosing function does neither — the
                    // eval still creates a fresh var in the caller's scope.
                    if b.own_scope {
                        if b.is_lexical {
                            return Err(self.throw_syntax(&format!(
                                "Identifier '{name}' has already been declared"
                            )));
                        }
                        continue;
                    }
                }
                if desc.is_global_var_scope {
                    // EvalDeclarationInstantiation: an eval var may not shadow
                    // a global lexical binding.
                    if self.global_lexicals.contains_key(name) {
                        return Err(self.throw_syntax(&format!(
                            "Identifier '{name}' has already been declared"
                        )));
                    }
                    // CanDeclareGlobalVar: a fresh global binding requires an
                    // extensible global object.
                    let g = self.realm.global;
                    let key = PropertyKey::str(name);
                    let (present, extensible) = {
                        let b = g.borrow();
                        (b.own_contains_key(&key), b.extensible)
                    };
                    if !present {
                        if !extensible {
                            return Err(self
                                .throw_type(&format!("Cannot declare global variable '{name}'")));
                        }
                        // CreateGlobalVarBinding(name, D=true): an EVAL-created
                        // global var is deletable (configurable), unlike a
                        // script-level one.
                        g.borrow_mut()
                            .own_insert(key, Property::data(Value::Undefined));
                    }
                } else {
                    // Function-scope eval var: lives on the caller frame's
                    // eval-vars object (created by InitEvalVars at entry).
                    let ev = match &frame.eval_vars {
                        Some(o) => *o,
                        None => {
                            let o =
                                self.alloc(crate::value::ObjectData::new(None, Internal::Ordinary));
                            self.mark_eval_vars_scope(&o);
                            frame.with_scope.insert(0, o);
                            frame.eval_vars = Some(o);
                            o
                        }
                    };
                    let key = PropertyKey::str(name);
                    if !ev.borrow().own_contains_key(&key) {
                        let mut p = Property::data(Value::Undefined);
                        p.enumerable = true;
                        ev.borrow_mut().own_insert(key, p);
                    }
                }
            }
        }
        // Wire the body's upvalues to the caller frame's live cells.
        let mut upvalues = crate::value::Upvalues::new();
        for uv in &compiled.proto.upvalues {
            let idx = match *uv {
                UpvalueSource::ParentCell(i) => i as usize,
                UpvalueSource::ParentUpvalue(_) => {
                    return Err(self.throw_type("internal: eval upvalue shape"))
                }
            };
            let b = desc
                .bindings
                .get(idx)
                .ok_or_else(|| self.throw_type("internal: eval binding index"))?;
            let cell = match b.slot {
                crate::bytecode::EvalSlot::Cell(i) => frame.cells[i as usize].clone(),
                crate::bytecode::EvalSlot::Upvalue(i) => frame.func.upvalues[i as usize].clone(),
            };
            upvalues.push(cell);
        }
        let bf = Rc::new(BytecodeFunction {
            proto: Rc::new(compiled.proto).into(),
            upvalues,
            home_object: frame.func.home_object,
            is_class_ctor: false,
            captured_with: frame.with_scope.clone(),
            // The eval body resolves `#x` against the caller's private scope.
            captured_priv_env: frame.priv_env.clone(),
        });
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            self.call_depth -= 1;
            return Err(self.throw_range("Maximum call stack size exceeded"));
        }
        let eframe = self.make_frame(bf, frame.this.clone(), &[], frame.new_target.clone());
        let flow = self.run_frame(eframe);
        self.call_depth -= 1;
        match flow {
            Flow::Return(v) => Ok(v),
            Flow::Throw(e) => Err(e),
            Flow::Suspend(_) => Err(self.throw_type("internal: eval body suspended")),
        }
    }

    /// Park the source position of a freshly-raised throw on the frame (see
    /// `Frame::unwind_pos`). Cold and never inlined: it is called from the
    /// interpreter hot loops, whose native frame size bounds JS recursion
    /// depth.
    #[cold]
    #[inline(never)]
    fn park_unwind_pos(frame: &mut Frame, pos: Option<u32>) {
        if frame.unwind_pos.is_none() {
            frame.unwind_pos = pos;
        }
    }

    fn do_completion(&mut self, frame: &mut Frame, comp: Completion) -> Result<Ctl, Value> {
        let boundary = match &comp {
            Completion::Jump { boundary, .. } => *boundary as usize,
            _ => 0,
        };
        // One-shot: an internal (await-rejection) throw resumption passes
        // `yield*` delegation handlers by — only external `.throw()` delegates.
        let skip_delegation = std::mem::take(&mut frame.skip_delegation_throw);
        while frame.handlers.len() > boundary {
            let h = frame.handlers.pop().unwrap();
            frame.stack.truncate(h.stack_depth);
            // Discard any `with` environments entered after this handler.
            frame.with_scope.truncate(h.with_depth);
            // Restore the private-environment chain (a class definition that
            // threw mid-evaluation must not leak its private scope).
            frame.priv_env = h.priv_env.clone();
            // Abort any finalizer regions inner to this handler: their parked
            // completions are superseded by `comp`.
            frame.finally_parks.truncate(h.finally_parks_depth);
            if let Completion::Throw(err) = &comp {
                if let Some(catch_ip) = h.catch_ip {
                    if !(skip_delegation && h.delegation) {
                        frame.stack.push(err.clone());
                        // The throw is handled: drop the parked unwind
                        // position so a later, unrelated throw is not
                        // attributed to this one's origin.
                        frame.unwind_pos = None;
                        return Ok(Ctl::Jump(catch_ip as usize));
                    }
                }
            }
            // `yield*` return delegation: a `.return(v)` resumption crossing
            // the delegation handler is forwarded to the inner iterator's
            // `return` method instead of completing the outer generator.
            if let Completion::Return(v) = &comp {
                if let Some(return_ip) = h.delegation_return_ip {
                    frame.stack.push(v.clone());
                    return Ok(Ctl::Jump(return_ip as usize));
                }
            }
            if let Some(finally_ip) = h.finally_ip {
                frame.pending_completion = Some(comp);
                return Ok(Ctl::Jump(finally_ip as usize));
            }
        }
        match comp {
            Completion::Return(v) => Ok(Ctl::Return(v)),
            Completion::Throw(e) => Err(e),
            Completion::Jump { target, .. } => Ok(Ctl::Jump(target as usize)),
        }
    }

    #[inline]
    fn const_val(&self, frame: &Frame, idx: u32) -> Value {
        Self::const_of(&frame.func.proto.consts, idx)
    }

    /// [`Vm::const_val`] over a constant table the caller already holds.
    #[inline]
    fn const_of(consts: &[Const], idx: u32) -> Value {
        match &consts[idx as usize] {
            Const::Undefined => Value::Undefined,
            Const::Null => Value::Null,
            Const::Bool(b) => Value::Bool(*b),
            Const::Number(n) => Value::Number(*n),
            Const::String(s) => Value::String(s.clone()),
            Const::Func(_) => Value::Undefined, // handled by Closure
            Const::BigInt(s) => {
                Value::bigint(parse_string_bigint(s).unwrap_or_else(|| num_bigint::BigInt::from(0)))
            }
        }
    }

    /// Resolve a private storage-key constant (`#x@<class id>`) through the
    /// frame's PrivateEnvironment chain to its runtime [`PrivateName`].
    fn resolve_private_name(&mut self, frame: &Frame, idx: u32) -> Result<PrivateName, Value> {
        let key = self.const_name(frame, idx);
        PrivateEnv::resolve(&frame.priv_env, key.as_str()).ok_or_else(|| {
            let desc = key
                .as_str()
                .rfind('@')
                .map_or(key.as_str(), |at| &key.as_str()[..at]);
            self.throw_syntax(&format!(
                "Private field '{desc}' must be declared in an enclosing class"
            ))
        })
    }

    // =====================================================================
    // Shared op bodies (stack interpreter + register tier)
    //
    // These are the op implementations with nontrivial inline logic — the
    // key-verified inline caches and the dense-element fast paths. Both
    // `step`/`step_cold` and `run_reg_frame` call them, so each op keeps
    // exactly ONE implementation and the two tiers cannot drift.
    // =====================================================================

    /// `Op::GetProp` / `ROp::GetProp` body: IC-accelerated named property
    /// read. See `FuncProto::ic` for the cache discipline (a stale hint is a
    /// miss, never a wrong answer).
    #[inline]
    pub(crate) fn ic_get_prop(
        &mut self,
        obj: &Value,
        name: &JsString,
        ic: Option<&crate::bytecode::IcEntry>,
    ) -> Result<Value, Value> {
        // Inline cache (key-verified hints; see `FuncProto::ic`).
        // Two levels:
        //  - `holder == None`: the receiver's OWN data property at
        //    `slot` (ordinary objects).
        //  - `holder == Some(p)`: a data property at `slot` on `p`,
        //    verified to still be the receiver's DIRECT prototype and
        //    not shadowed by an own property — the method-lookup
        //    pattern (`arr.push`, class instances calling prototype
        //    methods). Array receivers exclude keys with exotic own
        //    behavior (`length`, indices). Deeper chains, accessors,
        //    proxies, and every other exotic fall to the unchanged
        //    slow path.
        // `str.length`: answered from the string itself (the key has exotic
        // behavior, so the caches below never hold it).
        if let Value::String(st) = obj {
            if name.is_str("length") {
                return Ok(Value::Number(st.len_utf16() as f64));
            }
        }
        // Set once the polymorphic entries were consulted (and missed) for
        // this receiver, so the tail below does not walk them again.
        let mut poly_missed = false;
        if let Value::Object(o) = obj {
            if let Some(ic) = ic {
                let b = o.borrow();
                let (is_ord, is_arr) = (
                    matches!(b.internal, Internal::Ordinary),
                    matches!(b.internal, Internal::Array(_)),
                );
                // Array exotics: `length` and index keys never take
                // the IC (they don't live in the props map). But `length`
                // on an array with no own props — the loop bound of every
                // non-kernelized `for (i = 0; i < arr.length; i++)` — is
                // answered directly from the dense Vec, mirroring
                // `get_from_object`'s array arm (a reified `length` can
                // only live in `props`, which is empty here).
                if is_arr && b.own_is_empty() && name.is_str("length") {
                    if let Internal::Array(a) = &b.internal {
                        // The register loop's next visit answers it before
                        // coming here (see `IcEntry::ARRAY_LENGTH`).
                        if ic.own_id.get() == 0 {
                            ic.own_slot.set(crate::bytecode::IcEntry::ARRAY_LENGTH);
                        }
                        return Ok(Value::Number(a.len() as f64));
                    }
                }
                let plain_key = !is_arr
                    || (!name.is_str("length")
                        && crate::value::canonical_index_bytes(name.wtf8_bytes()).is_none());
                if (is_ord || is_arr) && plain_key {
                    // Own-property hit: never touches the holder cell.
                    if is_ord {
                        // Shape-verified hit (docs §3.3): one `Rc::ptr_eq`
                        // replaces the key compare + probe — shape identity
                        // pins the key (and its attributes) at every slot;
                        // only the property KIND can differ, checked as
                        // before. Dictionary-mode receivers keep the
                        // key-verified slot hint unchanged.
                        let shape_ok = b.own_shape().is_some_and(|s| ic.own_is(s));
                        if shape_ok {
                            if let Some(PropertyKind::Data { value, .. }) =
                                b.own_kind_at(ic.own_slot.get() as usize)
                            {
                                let v = value.clone();
                                return Ok(v);
                            }
                        } else if b.own_shape().is_none() {
                            if let Some((PropertyKey::Str(k), prop)) =
                                b.own_get_index(ic.own_slot.get() as usize)
                            {
                                if let PropertyKind::Data { value, .. } = &prop.kind {
                                    if k == name {
                                        let v = value.clone();
                                        return Ok(v);
                                    }
                                }
                            }
                        }
                    }
                    // Proto hit: valid only when the receiver has no
                    // own props (nothing can shadow) and its CURRENT
                    // direct proto is the cached holder.
                    if b.own_is_empty() {
                        let holder = ic.holder();
                        if let Some(h) = &holder {
                            if b.proto.as_ref().is_some_and(|p| p.ptr_eq(h)) {
                                let hb = h.borrow();
                                // Holder identity is already verified; a
                                // shape-verified slot replaces the key
                                // compare when the holder is shaped.
                                let shape_ok = hb.own_shape().is_some_and(|s| ic.proto_is(s));
                                if shape_ok {
                                    if let Some(PropertyKind::Data { value, .. }) =
                                        hb.own_kind_at(ic.proto_slot.get() as usize)
                                    {
                                        let v = value.clone();
                                        return Ok(v);
                                    }
                                } else if hb.own_shape().is_none() {
                                    if let Some((PropertyKey::Str(k), prop)) =
                                        hb.own_get_index(ic.proto_slot.get() as usize)
                                    {
                                        if let PropertyKind::Data { value, .. } = &prop.kind {
                                            if k == name {
                                                let v = value.clone();
                                                return Ok(v);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // The polymorphic entries come BEFORE any refill attempt:
                    // a site that settled on them (a method read off the
                    // prototype of an object that has own fields, a second
                    // shape, a getter) would otherwise pay a full — and
                    // failing — own-property lookup on every visit before
                    // reaching the entry that answers it.
                    match crate::ic::chain_lookup(o, ic) {
                        crate::ic::ChainHit::Value(v) => return Ok(v),
                        crate::ic::ChainHit::Getter(g) => {
                            drop(b);
                            return self.call(g, obj.clone(), &[]);
                        }
                        crate::ic::ChainHit::Miss => poly_missed = true,
                    }
                    // Refill: own data property first (ordinary only),
                    // then a one-level proto data property when no own
                    // props can shadow.
                    //
                    // A site whose monomorphic cache already holds ANOTHER
                    // shape keeps it: this receiver goes to the polymorphic
                    // entries below instead of evicting it on every visit.
                    let mono_taken =
                        ic.own_id.get() != 0 && b.own_shape().is_some_and(|s| !ic.own_is(s));
                    let key = PropertyKey::Str(name.clone());
                    if is_ord && !mono_taken {
                        if let Some((idx, _, prop)) = b.own_get_full(&key) {
                            if let PropertyKind::Data { value, .. } = &prop.kind {
                                ic.own_slot.set(idx as u32);
                                let v = value.clone();
                                ic.set_own_shape(b.own_shape().cloned());
                                return Ok(v);
                            }
                        }
                    }
                    if b.own_is_empty() && !mono_taken {
                        if let Some(p) = &b.proto {
                            let pb = p.borrow();
                            if matches!(pb.internal, Internal::Ordinary)
                                || matches!(pb.internal, Internal::Array(_))
                            {
                                if let Some((idx, _, prop)) = pb.own_get_full(&key) {
                                    if let PropertyKind::Data { value, .. } = &prop.kind {
                                        ic.proto_slot.set(idx as u32);
                                        let v = value.clone();
                                        let holder_obj = *p;
                                        ic.set_proto_shape(pb.own_shape().cloned());
                                        drop(pb);
                                        ic.set_holder(Some(holder_obj));
                                        return Ok(v);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Polymorphic entries (src/ic.rs): other shapes, prototype chains,
        // getters, absent keys, and non-plain-object receivers.
        if let Some(ic) = ic {
            if let Some(start) = self.lookup_start(obj) {
                let hit = if poly_missed {
                    crate::ic::ChainHit::Miss
                } else {
                    crate::ic::chain_lookup(&start, ic)
                };
                return match hit {
                    crate::ic::ChainHit::Value(v) => Ok(v),
                    crate::ic::ChainHit::Getter(g) => self.call(g, obj.clone(), &[]),
                    crate::ic::ChainHit::Miss => self.chain_get_fill(&start, obj, name, ic),
                };
            }
        }
        self.get_prop(obj, &PropertyKey::Str(name.clone()))
    }

    /// `Op::SetProp` / `ROp::SetProp` body: IC-accelerated named property
    /// write. Returns the value (the assignment expression's result).
    #[inline]
    pub(crate) fn ic_set_prop(
        &mut self,
        obj: &Value,
        name: &JsString,
        value: Value,
        strict: bool,
        ic: Option<&crate::bytecode::IcEntry>,
    ) -> Result<Value, Value> {
        // Inline cache (key-verified slot hint; see `FuncProto::ic`).
        // Fast path only when the receiver is an ordinary object whose
        // OWN property at the hinted slot is a WRITABLE data property —
        // per OrdinarySetWithOwnDescriptor that assignment updates the
        // value in place (attributes and slot order preserved, no
        // prototype setter can intervene). Everything else (missing own
        // key → proto-chain setters/read-only checks, accessors,
        // non-writable → strict TypeError, exotics) takes the
        // unchanged put_value path, which also refills the hint.
        if let Value::Object(o) = obj {
            if let Some(ic) = ic {
                let mut b = o.borrow_mut();
                if matches!(b.internal, Internal::Ordinary) {
                    // Shape-verified write (docs §3.3): a pointer compare.
                    // The site only ever records a WRITABLE data property,
                    // and a shape fixes its keys' attributes, so the shape
                    // match stands for the writable check; the slot is
                    // still checked to hold a value and not an accessor.
                    let shape_ok = b.own_shape().is_some_and(|s| ic.own_is(s));
                    if shape_ok {
                        if let Some(PropertyKind::Data { value: slot }) =
                            b.own_shaped_kind_at_mut(ic.own_slot.get() as usize)
                        {
                            Value::put(slot, value.clone());
                            return Ok(value);
                        }
                    } else if b.own_shape().is_none() {
                        if let Some((PropertyKey::Str(k), prop)) =
                            b.own_get_index_mut(ic.own_slot.get() as usize)
                        {
                            if k == name {
                                if let (true, PropertyKind::Data { value: slot }) =
                                    (prop.writable, prop.kind)
                                {
                                    Value::put(slot, value.clone());
                                    return Ok(value);
                                }
                            }
                        }
                    }
                    // Polymorphic entries (src/ic.rs): further shapes, and
                    // cached transitions for writes that add the property.
                    if let Some(cold) = ic.poly() {
                        if crate::ic::set_lookup(&mut b, cold, &value) {
                            return Ok(value);
                        }
                    }
                    let key = PropertyKey::Str(name.clone());
                    let new_shape = b.own_shape().cloned();
                    // A shape the site only adds the property to gives way
                    // to one it overwrites the property of.
                    let mono_taken = ic.own_id.get() != 0
                        && ic.own_slot.get() != crate::bytecode::IcEntry::ADDS
                        && new_shape.as_ref().is_some_and(|s| !ic.own_is(s));
                    let mut absent = true;
                    if let Some((idx, _, prop)) = b.own_get_full_mut(&key) {
                        absent = false;
                        if let (true, PropertyKind::Data { value: slot }) =
                            (prop.writable, prop.kind)
                        {
                            Value::put(slot, value.clone());
                            match new_shape {
                                Some(s) if mono_taken => Self::set_own_fill(ic, s, idx as u32),
                                s => {
                                    ic.own_slot.set(idx as u32);
                                    ic.set_own_shape(s);
                                }
                            }
                            return Ok(value);
                        }
                    }
                    if absent {
                        drop(b);
                        self.set_add_fill(o, name, value.clone(), strict, ic)?;
                        return Ok(value);
                    }
                }
            }
        }
        self.put_value(obj, &PropertyKey::Str(name.clone()), value.clone(), strict)?;
        Ok(value)
    }

    /// `Op::GetPropDynamic` / `ROp::GetElem` body: computed-key read with the
    /// dense-array integer fast path.
    #[inline]
    pub(crate) fn elem_get(&mut self, obj: &Value, key_v: &Value) -> Result<Value, Value> {
        // Integer fast path: `a[i]` on a dense array with an integral
        // Number key reads the element directly — skipping
        // ToPropertyKey's Number→String conversion (a float-format +
        // heap allocation per access!), the reparse back to an index,
        // and the property-map machinery. Only when no reified props
        // entry can shadow the dense element (`props.is_empty()`) and
        // the slot is a real element (in bounds, not a hole);
        // everything else takes the unchanged spec path.
        if let (Value::Object(o), Value::Number(n)) = (obj, key_v) {
            if let Some(iu) = dense_index(*n) {
                let b = o.borrow();
                if let Internal::Array(arr) = &b.internal {
                    if b.own_is_empty() {
                        if let Some(v) = arr.get(iu) {
                            if !matches!(v, Value::Hole) {
                                let v = v.clone();
                                return Ok(v);
                            }
                        }
                    }
                }
            }
        }
        // String fast path: `s[i]` with an integral in-bounds Number key
        // yields the code unit directly (O(1) on ASCII), skipping the
        // Number→String key conversion and the digit re-parse inside
        // `string_own_prop`. Out-of-bounds falls through — the spec path
        // climbs to String.prototype, which is observable.
        if let (Value::String(s), Value::Number(n)) = (obj, key_v) {
            if let Some(iu) = dense_index(*n) {
                if let Some(u) = s.code_unit_at(iu) {
                    return Ok(Value::String(JsString::from_code_units(&[u])));
                }
            }
        }
        // For-in cursor fast path: `obj[k]` where `k` is the key the last
        // guarded `for_in_next` step yielded on this very object reads the
        // recorded slot directly — no ToPropertyKey, no shape walk, no
        // prototype climb. Every ingredient is re-verified (same object,
        // shape unchanged since the step, same key, plain data slot), so
        // the hint can only miss into the generic path, never mis-read; an
        // own data property's [[Get]] is exactly its slot value.
        if let (Value::Object(o), Value::String(s)) = (obj, key_v) {
            if let Some(h) = self.forin_hint.take() {
                if o.ptr_eq(&h.obj) && *s == h.key {
                    let b = o.borrow();
                    if b.own_shape().is_some_and(|sh| Rc::ptr_eq(sh, &h.shape)) {
                        if let Some(PropertyKind::Data { value, .. }) =
                            b.own_kind_at(h.slot as usize)
                        {
                            let v = value.clone();
                            drop(b);
                            self.forin_hint.set(Some(h));
                            return Ok(v);
                        }
                    }
                }
                self.forin_hint.set(Some(h));
            }
        }
        // Computed STRING key on an ordinary object: an own data property's
        // [[Get]] is exactly its slot value, so resolve it with one own-map
        // probe and skip ToPropertyKey + the generic `get_prop` ceremony
        // (coercibility check, index-string parse, prototype climb). The
        // `buckets[kind]` / `table[name]` idiom. A miss (no own key, an
        // accessor, an exotic receiver) takes the unchanged path below.
        if let (Value::Object(o), Value::String(s)) = (obj, key_v) {
            let b = o.borrow();
            if matches!(b.internal, Internal::Ordinary) {
                let kind = match b.own_shape() {
                    Some(shape) => self
                        .find_str(shape, s)
                        .and_then(|(slot, _)| b.own_kind_at(slot as usize)),
                    None => b.own_get(&crate::value::StrKey(s)).map(|p| p.kind),
                };
                if let Some(PropertyKind::Data { value, .. }) = kind {
                    return Ok(value.clone());
                }
            }
        }
        // GetValue: RequireObjectCoercible(base) (via ToObject) throws
        // BEFORE ToPropertyKey coerces the key expression's value.
        self.require_object_coercible(obj, "read properties of")?;
        let key = self.to_property_key(key_v)?;
        self.get_prop(obj, &key)
    }

    /// `Op::SetPropDynamic` / `ROp::SetElem` body: computed-key write with
    /// the dense-array fast paths (in-place overwrite, hole fill, append).
    /// Returns the value (the assignment expression's result).
    #[inline]
    pub(crate) fn elem_set(
        &mut self,
        obj: &Value,
        key_v: &Value,
        value: Value,
        strict: bool,
    ) -> Result<Value, Value> {
        // Integer fast path mirroring `elem_get`: overwrite an
        // EXISTING dense element in place (an in-bounds non-hole dense
        // slot is a plain writable data property per the array exotic
        // [[Set]] — no setter, no length change, no extensibility
        // interaction), fill an in-bounds HOLE, or append at exactly
        // `length`. Filling and appending CREATE a property (the own
        // property is absent), so they additionally require the array
        // to be extensible (a sealed/prevented receiver must reject
        // through the generic path), the dense-storage bound (the
        // generic path owns that RangeError), and a prototype chain
        // with no reified entry at the index — OrdinarySet consults
        // the chain for an absent own property, so a proto accessor /
        // non-writable index must intercept via the generic path
        // (`protos_allow_index_create`). Gaps past the end, shadowed
        // elements, and non-arrays take the spec path.
        if let (Value::Object(o), Value::Number(n)) = (obj, key_v) {
            if let Some(i) = dense_index(*n) {
                let mut creates = None;
                {
                    let mut b = o.borrow_mut();
                    if b.own_is_empty() {
                        let extensible = b.extensible;
                        if let Internal::Array(arr) = &mut b.internal {
                            match arr.get_mut(i) {
                                Some(slot) if !matches!(slot, Value::Hole) => {
                                    *slot = value.clone();
                                    return Ok(value);
                                }
                                Some(_) => {
                                    if extensible {
                                        creates = Some(b.proto);
                                    }
                                }
                                None => {
                                    if extensible
                                        && i == arr.len()
                                        && i < crate::value::MAX_DENSE_ARRAY
                                    {
                                        creates = Some(b.proto);
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(proto) = creates {
                    if crate::value::protos_allow_index_create(proto, i as u32, 1) {
                        // No user code ran since the conditions were
                        // checked (same native frame), so they still
                        // hold.
                        let mut b = o.borrow_mut();
                        if let Internal::Array(arr) = &mut b.internal {
                            match arr.get_mut(i) {
                                Some(slot) => *slot = value.clone(),
                                None => arr.push(value.clone()),
                            }
                            return Ok(value);
                        }
                    }
                }
            }
        }
        // Computed STRING key on an ordinary object whose OWN property at
        // that key is a WRITABLE data property: per OrdinarySetWithOwn-
        // Descriptor the assignment updates the slot in place (no setter on
        // the chain can intervene, attributes and order are preserved) —
        // the same condition `ic_set_prop`'s fast path relies on, resolved
        // here with one own-map probe. `buckets[kind]++`'s write half.
        //
        // And when the key is ABSENT: a cached "this write appends the
        // property" for the receiver's shape and this key (src/ic.rs) —
        // the `props[name] = config[name]` copy loop. It is consulted
        // first: an entry for (shape, key) says the shape lacks the key.
        if let (Value::Object(o), Value::String(s)) = (obj, key_v) {
            let mut b = o.borrow_mut();
            if matches!(b.internal, Internal::Ordinary) {
                if self.keyed_add(&mut b, s, &value) {
                    return Ok(value);
                }
                // A shaped receiver's key is looked up through the VM's
                // table; `absent` is the key's absence either way.
                let found = b.own_shape().map(|shape| self.find_str(shape, s));
                let absent = match found {
                    Some(Some((slot, flags))) => {
                        if flags & crate::shape::ATTR_WRITABLE != 0 {
                            if let Some(PropertyKind::Data { value: cell }) =
                                b.own_shaped_kind_at_mut(slot as usize)
                            {
                                *cell = value.clone();
                                return Ok(value);
                            }
                        }
                        false
                    }
                    Some(None) => true,
                    None => match b.own_get_mut(&crate::value::StrKey(s)) {
                        Some(prop) => {
                            if let (true, PropertyKind::Data { value: slot }) =
                                (prop.writable, prop.kind)
                            {
                                *slot = value.clone();
                                return Ok(value);
                            }
                            false
                        }
                        None => true,
                    },
                };
                if absent {
                    drop(b);
                    self.keyed_add_fill(o, s, value.clone(), strict)?;
                    return Ok(value);
                }
            }
        }
        self.require_object_coercible(obj, "set properties of")?;
        let key = self.to_property_key(key_v)?;
        self.put_value(obj, &key, value.clone(), strict)?;
        Ok(value)
    }

    /// `Op::LoadGlobal` / `ROp::LoadGlobal` body: IC-accelerated global read.
    #[inline]
    pub(crate) fn ic_load_global(
        &mut self,
        name: JsString,
        ic: Option<&crate::bytecode::IcEntry>,
    ) -> Result<Value, Value> {
        let g = self.realm.global;
        // Shape-verified hit: the global object still has the shape this
        // site last resolved against, so the property sits at the cached
        // slot. The site also recorded how many global lexicals existed
        // then; they are only ever added, so an equal count means none has
        // come to shadow this name since.
        let lexicals = self.global_lexicals.len() as u32;
        if let Some(ic) = ic {
            if ic.proto_slot.get() == lexicals {
                let b = g.borrow();
                if b.own_shape().is_some_and(|s| ic.own_is(s)) {
                    if let Some(PropertyKind::Data { value, .. }) =
                        b.own_kind_at(ic.own_slot.get() as usize)
                    {
                        return Ok(value.clone());
                    }
                }
            }
        }
        // Global lexicals (script-level let/const/class) shadow global-object
        // properties. The emptiness check keeps the hot path one branch.
        if !self.global_lexicals.is_empty() {
            if let Some(lex) = self.global_lexicals.get(name.as_str()) {
                let v = lex.cell.borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference(&format!(
                        "Cannot access '{}' before initialization",
                        name.as_str()
                    )));
                }
                return Ok(v);
            }
        }
        // Key-verified slot hint, for a global object in dictionary mode
        // (a shaped one is answered above, or refilled below).
        if let Some(ic) = ic {
            let b = g.borrow();
            if b.own_shape().is_none() {
                if let Some((PropertyKey::Str(k), prop)) =
                    b.own_get_index(ic.own_slot.get() as usize)
                {
                    if let PropertyKind::Data { value, .. } = &prop.kind {
                        if k == &name {
                            let v = value.clone();
                            return Ok(v);
                        }
                    }
                }
            }
        }
        let key = PropertyKey::Str(name.clone());
        // Fast path: an own data property directly on the global object —
        // the case for every top-level `function`/`var`/`let` binding.
        // Resolves in a single hash with no prototype walk, and refills
        // the inline cache with the slot it finds.
        let fast = {
            let b = g.borrow();
            match b.own_get_full(&key) {
                Some((
                    idx,
                    _,
                    PropRef {
                        kind: PropertyKind::Data { value, .. },
                        ..
                    },
                )) => {
                    if let Some(ic) = ic {
                        ic.own_slot.set(idx as u32);
                        ic.set_own_shape(b.own_shape().cloned());
                        ic.proto_slot.set(lexicals);
                    }
                    Some(value.clone())
                }
                _ => None,
            }
        };
        match fast {
            Some(v) => Ok(v),
            None => {
                // Accessor global, or a binding inherited via the global's
                // prototype chain: fall back to the full [[Get]] (after the
                // unresolvable-reference check that yields a ReferenceError).
                if !self.has_own_or_proto(&g, &key) {
                    return Err(self.throw_reference(&format!("{} is not defined", name.as_str())));
                }
                self.get_prop(&Value::Object(g), &key)
            }
        }
    }

    /// `Op::StoreGlobal` / `ROp::StoreGlobal` body.
    #[inline]
    pub(crate) fn store_global(
        &mut self,
        name: JsString,
        v: Value,
        strict: bool,
    ) -> Result<(), Value> {
        // Global lexicals shadow the global object: TDZ before initialization,
        // TypeError on const reassignment, plain cell write otherwise.
        if !self.global_lexicals.is_empty() {
            if let Some(lex) = self.global_lexicals.get(name.as_str()) {
                if matches!(*lex.cell.borrow(), Value::Uninitialized) {
                    return Err(self.throw_reference(&format!(
                        "Cannot access '{}' before initialization",
                        name.as_str()
                    )));
                }
                if lex.is_const {
                    return Err(self.throw_type("Assignment to constant variable."));
                }
                let cell = lex.cell.clone();
                *cell.borrow_mut() = v;
                return Ok(());
            }
        }
        let g = self.realm.global;
        let key = PropertyKey::Str(name.clone());
        // A bare assignment to a name bound nowhere is an unresolvable
        // reference; PutValue on one throws ReferenceError in strict mode
        // (a global-object property anywhere on the proto chain counts as
        // resolvable). Sloppy mode creates the global property instead.
        if strict && !self.has_prop(&Value::Object(g), &key)? {
            return Err(self.throw_reference(&format!("{} is not defined", name.as_str())));
        }
        self.put_value(&Value::Object(g), &key, v, strict)
    }

    /// `Op::Closure` / `ROp::Closure` body: instantiate the nested function
    /// template at const index `idx`, capturing cells/upvalues from `frame`
    /// (plus the active with-scope, private-env, and [[HomeObject]]).
    pub(crate) fn closure_from_const(&mut self, frame: &Frame, idx: u32) -> Result<Value, Value> {
        let proto = match &frame.func.proto.consts[idx as usize] {
            Const::Func(p) => p.clone(),
            _ => return Err(self.throw_type("internal: bad closure const")),
        };
        let upvalues: crate::value::Upvalues = proto
            .upvalues()
            .iter()
            .map(|src| match src {
                UpvalueSource::ParentCell(idx) => frame.cells[*idx as usize].clone(),
                UpvalueSource::ParentUpvalue(idx) => frame.func.upvalues[*idx as usize].clone(),
            })
            .collect();
        let inherit_home = proto.kind().is_arrow() || proto.inherit_home();
        let f = self.make_closure(proto, upvalues);
        // Capture the active with-scope chain (closures defined inside
        // `with` resolve free identifiers against it after the block)
        // and the active private-environment chain (methods and
        // initializers defined inside class bodies resolve `#x`
        // against it). Arrows (and synthetic in-class closures) also
        // inherit the creating frame's [[HomeObject]], so `super.x`
        // inside them resolves like the enclosing method.
        if !frame.with_scope.is_empty()
            || frame.priv_env.is_some()
            || (inherit_home && frame.func.home_object.is_some())
        {
            if let Internal::Function(FunctionInner::Bytecode(bf)) = &mut f.borrow_mut().internal {
                let bf = Rc::make_mut(bf);
                bf.captured_with = frame.with_scope.clone();
                bf.captured_priv_env = frame.priv_env.clone();
                if inherit_home {
                    bf.home_object = frame.func.home_object;
                }
            }
        }
        Ok(Value::Object(f))
    }

    /// `Op::BindThisSloppy` / `ROp::BindThisSloppy` body.
    pub(crate) fn bind_this_sloppy(&mut self, t: Value) -> Result<Value, Value> {
        Ok(match t {
            Value::Undefined | Value::Null => Value::Object(self.realm.global),
            Value::Object(_) => t,
            // A primitive `this` is boxed (ToObject) in sloppy mode.
            other => Value::Object(self.to_object(&other)?),
        })
    }

    /// `Op::LoadRestArgs` / `ROp::RestArgs` body.
    pub(crate) fn rest_args(&mut self, frame: &Frame, n: u32) -> Value {
        let rest: Vec<Value> = if (n as usize) < frame.args.len() {
            frame.args[n as usize..].to_vec()
        } else {
            Vec::new()
        };
        Value::Object(self.new_array(rest))
    }

    /// `Op::DeclareGlobal` / `ROp::DeclareGlobal` body.
    /// `Op::GlobalDeclChecks` body: GlobalDeclarationInstantiation's collision
    /// checks, all of them before any binding is created (a failing script
    /// leaves the global environment untouched).
    pub(crate) fn global_decl_checks(
        &mut self,
        decls: &crate::bytecode::GlobalDecls,
    ) -> Result<(), Value> {
        let g = self.realm.global;
        for name in &decls.lex_names {
            if self.global_lexicals.contains_key(name) {
                return Err(
                    self.throw_syntax(&format!("Identifier '{name}' has already been declared"))
                );
            }
            // HasRestrictedGlobalProperty: an existing NON-configurable own
            // property of the global object (e.g. `undefined`, or a
            // script-created `var`) may not be shadowed by a lexical.
            let restricted = matches!(
                g.borrow().own_get(&PropertyKey::str(name)),
                Some(PropRef {
                    configurable: false,
                    ..
                })
            );
            if restricted {
                return Err(
                    self.throw_syntax(&format!("Identifier '{name}' has already been declared"))
                );
            }
        }
        for name in &decls.var_names {
            if self.global_lexicals.contains_key(name) {
                return Err(
                    self.throw_syntax(&format!("Identifier '{name}' has already been declared"))
                );
            }
        }
        Ok(())
    }

    pub(crate) fn declare_global(&mut self, name: JsString, deletable: bool) -> Result<(), Value> {
        // A global var/function may not shadow a global lexical binding
        // (GlobalDeclarationInstantiation / EvalDeclarationInstantiation both
        // check HasLexicalDeclaration first).
        if !self.global_lexicals.is_empty() && self.global_lexicals.contains_key(name.as_str()) {
            return Err(self.throw_syntax(&format!(
                "Identifier '{}' has already been declared",
                name.as_str()
            )));
        }
        let g = self.realm.global;
        let key = PropertyKey::Str(name.clone());
        let (present, extensible) = {
            let b = g.borrow();
            (b.own_contains_key(&key), b.extensible)
        };
        if !present {
            // CanDeclareGlobalVar/Function: needs an extensible global.
            if !extensible {
                return Err(self.throw_type(&format!("Cannot declare global '{}'", name.as_str())));
            }
            // CreateGlobalVarBinding(N, D): writable, enumerable;
            // configurable only for eval-created bindings.
            g.borrow_mut().own_insert(
                key,
                Property {
                    kind: PropertyKind::Data {
                        value: Value::Undefined,
                    },
                    writable: true,
                    enumerable: true,
                    configurable: deletable,
                },
            );
        }
        Ok(())
    }

    /// `Op::CanDeclareGlobalFunc` / `ROp::CanDeclareGlobalFunc` body.
    pub(crate) fn can_declare_global_func(&mut self, name: JsString) -> Result<(), Value> {
        let g = self.realm.global;
        let key = PropertyKey::Str(name.clone());
        // CanDeclareGlobalFunction (9.1.1.4.16): an existing
        // non-configurable property is acceptable only if it is a
        // writable, enumerable data property; otherwise (or, when
        // absent, on a non-extensible global) the declaration fails.
        let definable = {
            let b = g.borrow();
            match b.own_get(&key) {
                None => b.extensible,
                Some(p) => {
                    p.configurable
                        || matches!(
                            &p.kind,
                            PropertyKind::Data { .. }
                                if p.writable && p.enumerable
                        )
                }
            }
        };
        if !definable {
            return Err(self.throw_type(&format!(
                "Cannot declare global function '{}'",
                name.as_str()
            )));
        }
        Ok(())
    }

    /// `Op::DefineGlobalFunc` / `ROp::DefineGlobalFunc` body.
    pub(crate) fn define_global_func(&mut self, name: JsString, value: Value, deletable: bool) {
        let g = self.realm.global;
        let key = PropertyKey::Str(name.clone());
        // CreateGlobalFunctionBinding (9.1.1.4.18): an absent or
        // configurable existing property is (re)defined with function
        // attributes; a non-configurable one keeps its attributes and
        // is just assigned the new value.
        let redefine = {
            let b = g.borrow();
            match b.own_get(&key) {
                None => true,
                Some(p) => p.configurable,
            }
        };
        let mut b = g.borrow_mut();
        if redefine {
            b.own_insert(
                key,
                Property {
                    kind: PropertyKind::Data { value },
                    writable: true,
                    enumerable: true,
                    configurable: deletable,
                },
            );
        } else if let Some(p) = b.own_get_mut(&key) {
            if let PropertyKind::Data { value: slot, .. } = p.kind {
                *slot = value;
            }
        }
    }

    /// `Op::GetTemplateObject` / `ROp::GetTemplateObject` body: the cached,
    /// frozen template object, keyed by `(proto pointer, index)`.
    pub(crate) fn template_object(&mut self, frame: &Frame, idx: u32) -> Result<Value, Value> {
        let key = (Rc::as_ptr(&frame.func.proto) as *const () as usize, idx);
        if let Some(o) = self.template_cache.get(&key) {
            return Ok(Value::Object(*o));
        }
        let parts = frame.func.proto.templates[idx as usize].clone();
        // Cooked strings (an illegal escape cooks to `undefined`).
        let cooked: Vec<Value> = parts
            .cooked
            .iter()
            .map(|c| match c {
                Some(s) => Value::String(JsString::from_rc_str(s.clone())),
                None => Value::Undefined,
            })
            .collect();
        let arr = self.new_array(cooked);
        let raw: Vec<Value> = parts
            .raw
            .iter()
            .map(|s| Value::String(JsString::from_rc_str(s.clone())))
            .collect();
        let raw_arr = self.new_array(raw);
        // The `raw` array is frozen; `raw` is a non-enumerable,
        // non-writable, non-configurable own property of the
        // template object, which is itself frozen (spec
        // GetTemplateObject / TemplateString integrity).
        crate::builtins::fundamental::set_integrity_level(self, &raw_arr, true)?;
        arr.borrow_mut().own_insert(
            PropertyKey::str("raw"),
            Property {
                kind: PropertyKind::Data {
                    value: Value::Object(raw_arr),
                },
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        crate::builtins::fundamental::set_integrity_level(self, &arr, true)?;
        self.template_cache.insert(key, arr);
        Ok(Value::Object(arr))
    }

    /// `Op::ArraySpread` / `ROp::ArraySpread` body.
    pub(crate) fn array_spread(&mut self, arr_v: &Value, src: &Value) -> Result<(), Value> {
        let items = self.iterate_to_vec(src)?;
        if let Value::Object(a) = arr_v {
            let mut b = a.borrow_mut();
            if let Internal::Array(elems) = &mut b.internal {
                elems.extend(items);
            }
        }
        Ok(())
    }

    /// The six `Op::Define*` / `ROp::DefineProp` bodies.
    pub(crate) fn define_prop_kind(
        &mut self,
        kind: crate::reg::DefKind,
        obj: &Value,
        key_v: &Value,
        value: Value,
    ) -> Result<(), Value> {
        use crate::reg::DefKind;
        let key = self.to_property_key(key_v)?;
        match kind {
            DefKind::Field => {
                if let Value::Object(o) = obj {
                    crate::builtins::fundamental::create_data_property_or_throw(
                        self, o, &key, value,
                    )?;
                }
            }
            DefKind::Method => {
                // Class methods are non-enumerable (writable, configurable),
                // defined with DefinePropertyOrThrow (a non-configurable own
                // key — e.g. a computed static "prototype" — is a TypeError).
                self.check_redefinable(obj, &key)?;
                if let Value::Object(o) = obj {
                    o.borrow_mut().own_insert(key, Property::builtin(value));
                }
            }
            DefKind::Getter => {
                self.check_redefinable(obj, &key)?;
                self.define_accessor_with(obj, key, Some(value), None, true);
            }
            DefKind::Setter => {
                self.check_redefinable(obj, &key)?;
                self.define_accessor_with(obj, key, None, Some(value), true);
            }
            DefKind::MethodGetter => {
                self.check_redefinable(obj, &key)?;
                self.define_accessor_with(obj, key, Some(value), None, false);
            }
            DefKind::MethodSetter => {
                self.check_redefinable(obj, &key)?;
                self.define_accessor_with(obj, key, None, Some(value), false);
            }
        }
        Ok(())
    }

    /// `Op::SetHomeObject` / `ROp::SetHomeObject` body (MakeMethod).
    pub(crate) fn set_home_object_op(home: &Value, method: &Value) {
        if let (Value::Object(home), Value::Object(m)) = (home, method) {
            if let Internal::Function(FunctionInner::Bytecode(bf)) = &mut m.borrow_mut().internal {
                Rc::make_mut(bf).home_object = Some(*home);
            }
        }
    }

    /// `Op::ObjectSpread` / `ROp::ObjectSpread` body.
    pub(crate) fn object_spread(&mut self, target: &Value, src: &Value) -> Result<(), Value> {
        if let Value::Object(t) = target {
            if let Value::Object(s) = src {
                // An ordinary source whose keys are its shape's plan: the
                // plan is the key list (shared, not copied into a new one).
                if let Some(plan) = self.plain_enumerable_keys(s) {
                    for k in plan.iter() {
                        let val = self.get_prop(src, k)?;
                        t.borrow_mut().own_insert(k.clone(), Property::data(val));
                    }
                    return Ok(());
                }
                for k in self.enumerable_own_keys_dyn(s)? {
                    let val = self.get_prop(src, &k)?;
                    t.borrow_mut().own_insert(k, Property::data(val));
                }
            } else if let Value::String(st) = src {
                // A string's index properties are its UTF-16 CODE UNITS (an
                // astral char spreads as two one-unit strings; a lone
                // surrogate is preserved, not replaced).
                let units = st.to_utf16_vec();
                for (i, u) in units.iter().enumerate() {
                    t.borrow_mut().own_insert(
                        PropertyKey::from_index(i as u32),
                        Property::data(Value::String(JsString::from_code_units(&[*u]))),
                    );
                }
            }
        }
        Ok(())
    }

    /// `Op::CopyDataPropertiesExcept` / `ROp::CopyDataPropsExcept` body
    /// (keys already converted to property keys, in stack order).
    pub(crate) fn copy_data_props_except(
        &mut self,
        target: &Value,
        src: &Value,
        excluded: &[PropertyKey],
    ) -> Result<(), Value> {
        if let Value::Object(t) = target {
            if let Value::Object(s) = src {
                // Excluded keys are skipped before ANY source access
                // (CopyDataProperties step 4.b.i): a proxy source must
                // not observe a [[GetOwnProperty]]/[[Get]] for them.
                for k in self.enumerable_own_keys_excluding(s, excluded)? {
                    let val = self.get_prop(src, &k)?;
                    t.borrow_mut().own_insert(k, Property::data(val));
                }
            } else if let Value::String(st) = src {
                // A primitive-string source contributes its index keys — one
                // per UTF-16 code unit (see object_spread above).
                let units = st.to_utf16_vec();
                for (i, u) in units.iter().enumerate() {
                    let k = PropertyKey::from_index(i as u32);
                    if excluded.contains(&k) {
                        continue;
                    }
                    t.borrow_mut().own_insert(
                        k,
                        Property::data(Value::String(JsString::from_code_units(&[*u]))),
                    );
                }
            }
        }
        Ok(())
    }

    /// `Op::SetFunctionNameFromKey` / `ROp::SetFunctionNameFromKey` body.
    pub(crate) fn set_function_name_from_key(
        &mut self,
        key: &Value,
        value: &Value,
        prefix: JsString,
    ) {
        if let Value::Object(f) = value {
            if f.borrow().is_callable() {
                let base = match key {
                    Value::Symbol(sym) => match sym.description() {
                        Some(d) => format!("[{d}]"),
                        None => String::new(),
                    },
                    other => self.to_string_lossy(other),
                };
                let name = if prefix.as_str().is_empty() {
                    base
                } else {
                    format!("{} {}", prefix.as_str(), base)
                };
                f.borrow_mut().own_insert(
                    PropertyKey::str("name"),
                    Property {
                        kind: PropertyKind::Data {
                            value: Value::str(name),
                        },
                        writable: false,
                        enumerable: false,
                        configurable: true,
                    },
                );
            }
        }
    }

    /// `Op::SetProtoFromLiteral` / `ROp::SetProtoFromLiteral` body.
    pub(crate) fn set_proto_from_literal(obj: &Value, v: Value) {
        if let Value::Object(o) = obj {
            match v {
                Value::Object(p) => o.borrow_mut().set_proto(Some(p)),
                Value::Null => o.borrow_mut().set_proto(None),
                // Non-object, non-null values are silently ignored.
                _ => {}
            }
        }
    }

    /// `Op::DeleteProp` / `ROp::DelProp` body.
    pub(crate) fn del_prop_named(
        &mut self,
        obj: Value,
        name: JsString,
        strict: bool,
    ) -> Result<Value, Value> {
        // `delete base.x` does ToObject(base) (spec step 5.b): a
        // nullish base is a TypeError before any delete is attempted.
        self.require_object_coercible(&obj, "delete properties of")?;
        let r = self.delete_prop(&obj, &PropertyKey::Str(name.clone()))?;
        // Strict-mode `delete` that fails throws (spec 13.5.1.2 step 5.c).
        if !r && strict {
            return Err(self.throw_type(&format!(
                "Cannot delete property '{}' in strict mode",
                name.as_str()
            )));
        }
        Ok(Value::Bool(r))
    }

    /// `Op::DeletePropDynamic` / `ROp::DelElem` body.
    pub(crate) fn del_prop_dynamic(
        &mut self,
        obj: Value,
        key_v: Value,
        strict: bool,
    ) -> Result<Value, Value> {
        self.require_object_coercible(&obj, "delete properties of")?;
        let key = self.to_property_key(&key_v)?;
        let r = self.delete_prop(&obj, &key)?;
        if !r && strict {
            return Err(self.throw_type("Cannot delete property in strict mode"));
        }
        Ok(Value::Bool(r))
    }

    /// `Op::ConcatStrings` / `ROp::ConcatStrings` body (template literals).
    pub(crate) fn concat_strings(&mut self, parts: &[Value]) -> Result<Value, Value> {
        let mut strs = Vec::with_capacity(parts.len());
        let mut total = 0usize;
        for p in parts {
            let s = self.to_js_string(p)?;
            // Same bound as `op_add`: a template-literal join in a doubling
            // loop (`` s = `${s}${s}` ``) must not grow without limit.
            total += s.byte_len();
            if total > crate::value::MAX_STRING_LEN {
                return Err(self.throw_range("invalid string length"));
            }
            strs.push(s);
        }
        // Fast path when every part is well-formed (the common case):
        // a plain UTF-8 join. Otherwise go through code units so a
        // surrogate straddling a boundary re-pairs (and lone surrogates
        // survive instead of becoming U+FFFD).
        let out = if strs.iter().all(|s| s.is_well_formed()) {
            let mut out = String::with_capacity(total);
            for s in &strs {
                out.push_str(s.as_str());
            }
            JsString::new(out)
        } else {
            let mut units = Vec::new();
            for s in &strs {
                units.extend(s.code_units());
            }
            JsString::from_code_units(&units)
        };
        Ok(Value::String(out))
    }

    /// `Op::ForInEnumerate` / `ROp::ForInEnumerate` body: push a fresh
    /// enumerator, returning its index value.
    pub(crate) fn for_in_enumerate(
        &mut self,
        frame: &mut Frame,
        v: &Value,
    ) -> Result<Value, Value> {
        // The guard (shape + per-key slots, recorded by the snapshot's own
        // iteration) proves every key still exists while the target's shape
        // stays pointer-identical — `for_in_next` then skips the per-key
        // liveness walk (see [`crate::vm::ForInGuard`]). Only meaningful
        // when the receiver itself is the enumerated object (a primitive's
        // wrapper is not the target).
        let (keys, guard) = self.for_in_keys(v)?;
        let target = match v {
            Value::Object(o) => Some(*o),
            _ => None,
        };
        let guard = if target.is_some() { guard } else { None };
        frame.enumerators.push((keys, 0, target, guard));
        Ok(Value::Number((frame.enumerators.len() - 1) as f64))
    }

    /// `Op::ForInNext` / `ROp::ForInNext` body: `(key, has_next)`. A key
    /// deleted (from both the object and its prototype chain) since the
    /// snapshot is skipped, per EnumerateObjectProperties.
    pub(crate) fn for_in_next(&self, frame: &mut Frame) -> (Value, Value) {
        let idx = frame.enumerators.len() - 1;
        let (keys, cursor, target, guard) = &mut frame.enumerators[idx];
        // Guarded fast path: while the target's shape is pointer-identical
        // to the snapshot shape, the target has exactly the snapshot's keys
        // (an add mints a new shape; a delete moves to another shape or to
        // dictionary mode, and only re-adding the very key it removed, in
        // place, leads back), so the key at the cursor is live without
        // walking the prototype chain. Publishing the (object, key, slot) hint lets the
        // loop body's `obj[k]` read the slot directly (see `elem_get`).
        if let (Some(t), Some(g)) = (&target, &guard) {
            if *cursor < keys.len()
                && t.borrow()
                    .own_shape()
                    .is_some_and(|s| Rc::ptr_eq(s, &g.shape))
            {
                let i = *cursor;
                *cursor += 1;
                let k = keys[i].clone();
                let slot = if g.identity {
                    Some(i as u32)
                } else {
                    g.slots.get(i).copied()
                };
                if let Some(slot) = slot {
                    self.forin_hint.set(Some(crate::vm::ForInHint {
                        obj: *t,
                        shape: g.shape.clone(),
                        key: k.clone(),
                        slot,
                    }));
                }
                return (Value::String(k), Value::Bool(true));
            }
        }
        while *cursor < keys.len() {
            let k = keys[*cursor].clone();
            *cursor += 1;
            let live = match target {
                Some(t) => {
                    // Exotic own keys (dense array indices, string/typed-array
                    // elements) live in `internal`, not `props` — walk the
                    // chain with the exotic-aware existence check. A Proxy
                    // level ends the walk as "live": its presence check is the
                    // trap, which this infallible path must not re-enter (the
                    // snapshot already consulted it).
                    let key = PropertyKey::Str(k.clone());
                    let mut cur = *t;
                    loop {
                        if matches!(cur.borrow().internal, crate::value::Internal::Proxy(_)) {
                            break true;
                        }
                        if crate::builtins::fundamental::own_property_exists(&cur, &key) {
                            break true;
                        }
                        let proto = cur.borrow().proto;
                        match proto {
                            Some(p) => cur = p,
                            None => break false,
                        }
                    }
                }
                None => true,
            };
            if live {
                return (Value::String(k), Value::Bool(true));
            }
        }
        (Value::Undefined, Value::Bool(false))
    }

    fn const_name(&self, frame: &Frame, idx: u32) -> JsString {
        match &frame.func.proto.consts[idx as usize] {
            Const::String(s) => s.clone(),
            _ => JsString::new(""),
        }
    }

    /// PutValue: strict-mode assignment (`Throw=true`) routes failed writes
    /// through `set_prop_strict` (which throws a TypeError); sloppy no-ops.
    fn put_value(
        &mut self,
        base: &Value,
        key: &PropertyKey,
        value: Value,
        strict: bool,
    ) -> Result<(), Value> {
        if strict {
            self.set_prop_strict(base, key, value)
        } else {
            self.set_prop(base, key, value)
        }
    }

    // =====================================================================
    // Register-tier execution (reg.rs; docs/js-performance-roadmap.md §3.5)
    // =====================================================================

    /// Execute a frame through its register program. Same observable
    /// behavior as `run_stack_frame` over the same proto by construction:
    /// every arm calls the SAME helper as its stack twin, and the reg-on/off
    /// differential corpus (`tests/reg.rs`) pins it. Register frames carry
    /// no try-handlers (functions with handlers decline translation), so a
    /// thrown error always tears the frame down; and no suspension ops
    /// translate, so this never returns `Flow::Suspend`.
    /// Run a register-tier frame. The loop exists in two copies: one that
    /// charges the op budget and polls for interruption before every op,
    /// and one with neither check compiled in, chosen once per activation.
    #[inline]
    fn run_reg_frame(&mut self, frame: Box<Frame>) -> Flow {
        if self.op_budget.is_some() || self.interrupt.is_some() {
            self.run_reg_frame_impl::<true>(frame)
        } else {
            self.run_reg_frame_impl::<false>(frame)
        }
    }

    /// One activation of this loop runs a whole chain of register-tier
    /// calls: a call to a plain function that has a register program does
    /// not recurse through Rust. The caller is parked on its callee's
    /// `Frame::caller` (where the collector reaches it from the running
    /// frame) with its resume point in `ip`, the callee
    /// becomes the current frame, and when it leaves its return value goes
    /// to the register the call names; an uncaught throw is handed back
    /// through the same resume prologue an `await` uses. The frame this
    /// activation started with is the one without a caller.
    fn run_reg_frame_impl<const COUNTING: bool>(&mut self, mut frame: Box<Frame>) -> Flow {
        use crate::reg::{ROp, RUnary};
        let mut poll: u32 = 0;
        // Registers 0..num_locals are the localized bindings (already sized
        // by `init_frame`); the rest are the canonical operand slots.
        // Grow-only, like `init_frame`: a pooled frame that last served a
        // larger function keeps its longer (all-`undefined`) register file.
        // Every frame is given the whole window before it becomes current:
        // here, and where a call enters its callee.
        if frame.locals.len() < REG_WINDOW {
            frame.locals.resize(REG_WINDOW, Value::Undefined);
        }
        // Whether the frame about to run may have something waiting for it:
        // a settled await's value or rejection (the frame this activation
        // starts with) or a callee's throw. A frame entered by a call, or
        // returned to with a value, has nothing, and skips the look.
        let mut resumed = true;
        'frame: loop {
            let proto_rc: Rc<crate::bytecode::FuncProto> = Rc::clone(frame.func.proto.get());
            let proto = &proto_rc;
            let Some(reg) = proto.reg.as_ref() else {
                unreachable!("the register loop runs only frames with a register program")
            };
            // Leave the current frame with `$flow`. The outermost frame returns
            // to Rust; an inner one hands its outcome to the caller parked
            // beneath it, doing exactly what the recursive call path does on the
            // way out (unwind record, trace exit, call depth).
            macro_rules! done {
                ($flow:expr) => {{
                    let outcome = $flow;
                    let Some(caller) = frame.caller.take() else {
                        self.recycle_frame(frame);
                        return outcome;
                    };
                    let token = frame.trace_token;
                    let callee = std::mem::replace(&mut frame, caller);
                    if callee.lean != 0 {
                        self.recycle_lean_frame(callee, reg.num_regs as usize);
                    } else {
                        self.recycle_frame(callee);
                    }
                    match outcome {
                        Flow::Return(v) => {
                            self.trace_exit(token, false);
                            // Straight into the register the caller's call
                            // op names (`Frame::ret_dst`).
                            let dst = frame.ret_dst as usize & RM;
                            Value::put(&mut frame.locals[dst], v);
                            resumed = false;
                        }
                        Flow::Throw(e) => {
                            let pos = self.throw_pos.take();
                            self.record_unwind_frame(&e, proto, pos);
                            self.trace_exit(token, true);
                            frame.pending_throw = Some(e);
                            resumed = true;
                        }
                        Flow::Suspend(_) => unreachable!("a plain function does not suspend"),
                    }
                    self.call_depth -= 1;
                    continue 'frame;
                }};
            }
            // The register file as a fixed-size window: every register index is
            // masked to the window (`RM`), so the compiler can prove each access
            // in bounds and emits no check. `regify` refuses a function whose
            // register count exceeds the window, so the mask never changes an
            // index. The window borrows only `frame.locals`; anything that takes
            // the whole frame ends the borrow and `win!` re-derives it.
            const RM: usize = REG_WINDOW - 1;
            macro_rules! win {
                () => {
                    <&mut [Value; REG_WINDOW]>::try_from(&mut frame.locals[..REG_WINDOW])
                        .expect("register window")
                };
            }
            // A direct call that bound the parameters itself enters past the
            // argument loads (`RegProto::direct_args`); a frame resumed after an
            // `await` enters at the op after its `ROp::Await`; every other entry
            // is 0.
            let mut pc: usize = frame.ip;
            // Resuming a suspended frame (mirror of the stack loop's prologue):
            // the awaited result arrives on the otherwise unused operand stack
            // (`resume_frame`) and belongs in the await's destination register;
            // a rejection arrives as `pending_throw` and is raised at the await.
            // A call's result is already in its register (`done!`); what the
            // callee threw arrives as `pending_throw` too, raised at the call.
            // Only `await` suspends a register frame, so `pending_return` (a
            // generator's `.return()`) never reaches one.
            debug_assert!(frame.pending_return.is_none());
            debug_assert!(resumed || (frame.pending_throw.is_none() && frame.stack.is_empty()));
            if !resumed {
            } else if let Some(e) = frame.pending_throw.take() {
                let at = reg.pos.get(pc.saturating_sub(1)).copied();
                match self.reg_do_completion(
                    &mut frame,
                    proto.num_locals as usize,
                    Completion::Throw(e),
                    at,
                ) {
                    Ok(RegCtl::Jump(t)) => pc = t,
                    Ok(RegCtl::Return(v)) => {
                        if let Some(p) = &self.module_capture_proto {
                            if Rc::ptr_eq(proto, p) {
                                self.module_capture = Some(frame.cells.clone());
                            }
                        }
                        done!(Flow::Return(v));
                    }
                    Err(e) => {
                        self.throw_pos = frame.unwind_pos.take().or(at);
                        done!(Flow::Throw(e))
                    }
                }
            } else if let Some(v) = frame.stack.pop() {
                match reg.code.get(pc.wrapping_sub(1)) {
                    Some(ROp::Await { dst, .. }) => {
                        Value::put(&mut frame.locals[*dst as usize & RM], v);
                    }
                    _ => unreachable!("a register frame is resumed only at an await"),
                }
            }
            let mut regs = win!();
            // Budget + cooperative cancellation mirror the stack loop's
            // `counting` protocol (one predicted branch when neither is
            // installed). Each register op charges its EXACT stack-op units
            // (`RegProto::costs`): the charge is hard-checked BEFORE the op —
            // the budget-exceeded throw fires exactly where the stack loop's
            // per-op check would have, and no op the stack tier would not have
            // reached can run. Pure stack ops charge at the NEXT anchor on
            // their path (see `RegProto::costs` for why that is exact).
            let costs = &reg.costs[..];
            let code = &reg.code[..];
            // The const table as a local slice: `Const`/`ArithK`/`AddK` read it
            // on every iteration of glue loops, and going through
            // `frame.func.proto.consts` was three dependent loads plus a call.
            let consts = &proto.consts[..];
            let num_locals = proto.num_locals as usize;
            // The program counter is a cursor over the code slice rather than
            // an index: fetching the next op is then one bounds test and one
            // pointer step, with no index to scale and no slice base to
            // reload. `pc!()` recovers the index of the next op for the few
            // places that want one (a call's resume point, a throw's
            // position, the budget charge).
            let mut ops = code[pc..].iter();
            macro_rules! pc {
                () => {
                    code.len() - ops.len()
                };
            }
            // Branch to `target`; a backward branch (a loop back-edge) is a
            // safepoint. Everything live is in the frame at a branch op.
            macro_rules! jump {
                ($t:expr) => {{
                    let t = $t as usize;
                    let dest = &code[t..];
                    // Whether a collection is due is asked first and alone:
                    // it almost never is, and then the branch costs one
                    // flag test, with the direction of the jump left
                    // uncomputed.
                    if self.gc_due.get() {
                        let backward = dest.len() > ops.len();
                        if backward && self.gc_block == 0 {
                            self.gc_safepoint(&frame);
                            regs = win!();
                        }
                    }
                    ops = dest.iter();
                }};
            }
            loop {
                if COUNTING {
                    if let Some(budget) = self.op_budget.as_mut() {
                        let pc = pc!();
                        let cost = u64::from(costs[pc]);
                        if *budget < cost {
                            *budget = 0;
                            // Uncatchable so execution is guaranteed to terminate.
                            self.throw_pos = reg.pos.get(pc).copied();
                            done!(Flow::Throw(self.throw_range("execution budget exceeded")));
                        }
                        *budget -= cost;
                    }
                    if self.interrupt.is_some() {
                        poll = poll.wrapping_add(1);
                        if poll & 0xFF == 0 {
                            if let Some(flag) = &self.interrupt {
                                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                                    self.op_budget = Some(0);
                                    self.throw_pos = reg.pos.get(pc!()).copied();
                                    done!(Flow::Throw(self.throw_range("execution interrupted")));
                                }
                            }
                        }
                    }
                }
                let Some(op) = ops.next() else {
                    unreachable!("a register program ends in a return")
                };
                #[cfg(feature = "reg-histogram")]
                crate::regstats::record(op, &proto.name, pc!() - 1);
                // Take-aware operand read: the translator tags a source index
                // with `reg::TAKE` when the op consumes a dying stack temp —
                // the value MOVES out (no `Rc` round-trip) and the dead slot
                // holds `Undefined` until its next definition. Untagged reads
                // clone as before (locals and shared alias slots).
                macro_rules! rd {
                    ($i:expr) => {{
                        let i = $i as usize;
                        if i & crate::reg::TAKE as usize != 0 {
                            std::mem::replace(&mut regs[i & RM], Value::Undefined)
                        } else {
                            regs[i & RM].clone()
                        }
                    }};
                }
                macro_rules! wr {
                    ($i:expr, $v:expr) => {{
                        let v = $v;
                        Value::put(&mut regs[$i as usize & RM], v)
                    }};
                }
                // Borrow-or-take operand read for ops whose helper takes the
                // operand by REFERENCE: a live register is borrowed in place (no
                // `Rc` bump/release pair), a dying temp (`TAKE`) moves out into
                // `$slot` so its release stays this op's. `$slot` is a `let`
                // binding declared by the caller (`let taken;`).
                macro_rules! rref {
                    ($i:expr, $slot:ident) => {{
                        let i = $i as usize;
                        if i & crate::reg::TAKE as usize != 0 {
                            $slot = crate::value::Taken::new(std::mem::replace(
                                &mut regs[i & RM],
                                Value::Undefined,
                            ));
                            &*$slot
                        } else {
                            &regs[i & RM]
                        }
                    }};
                }
                // Two-operand form of `rref!`: both TAKE moves happen before
                // either borrow (the borrow checker will not let a second move
                // follow a live borrow of the register file).
                macro_rules! rref2 {
                    ($a:expr, $b:expr, $ta:ident, $tb:ident) => {{
                        let (ia, ib) = ($a as usize, $b as usize);
                        $ta = if ia & crate::reg::TAKE as usize != 0 {
                            Some(crate::value::Taken::new(std::mem::replace(
                                &mut regs[ia & RM],
                                Value::Undefined,
                            )))
                        } else {
                            None
                        };
                        $tb = if ib & crate::reg::TAKE as usize != 0 {
                            Some(crate::value::Taken::new(std::mem::replace(
                                &mut regs[ib & RM],
                                Value::Undefined,
                            )))
                        } else {
                            None
                        };
                        let ra: &Value = match &$ta {
                            Some(v) => v,
                            None => &regs[ia & RM],
                        };
                        let rb: &Value = match &$tb {
                            Some(v) => v,
                            None => &regs[ib & RM],
                        };
                        (ra, rb)
                    }};
                }
                // Frame exit with the module-linker snapshot (mirror of the
                // stack loop's `Ctl::Return` arm).
                macro_rules! ret {
                    ($v:expr) => {{
                        let v = $v;
                        if let Some(p) = &self.module_capture_proto {
                            if Rc::ptr_eq(&proto, p) {
                                self.module_capture = Some(frame.cells.clone());
                            }
                        }
                        done!(Flow::Return(v));
                    }};
                }
                // Dispatch an abrupt (or return) completion through the frame's
                // try-handlers — the register-mode `do_completion`.
                macro_rules! complete {
                    ($comp:expr) => {{
                        // The position rides as an argument (not a local) so the
                        // macro's many expansions do not grow this hot frame —
                        // 2000-deep JS recursion must exhaust the depth guard
                        // before the native stack. `reg_do_completion` parks it
                        // for original-site throw attribution.
                        match self.reg_do_completion(
                            &mut frame,
                            num_locals,
                            $comp,
                            reg.pos.get(pc!() - 1).copied(),
                        ) {
                            Ok(RegCtl::Jump(t)) => {
                                ops = code[t..].iter();
                                regs = win!();
                                continue;
                            }
                            Ok(RegCtl::Return(v)) => ret!(v),
                            Err(e) => {
                                // Unhandled throw: `pc` already advanced past the
                                // op that raised (or propagated) it.
                                self.throw_pos = frame
                                    .unwind_pos
                                    .take()
                                    .or_else(|| reg.pos.get(pc!() - 1).copied());
                                done!(Flow::Throw(e))
                            }
                        }
                    }};
                }
                macro_rules! tryv {
                    ($e:expr) => {
                        match $e {
                            Ok(v) => v,
                            Err(e) => complete!(Completion::Throw(e)),
                        }
                    };
                }
                // A TDZ read outside any handler is overwhelmingly common; the
                // checked form routes the ReferenceError like any other throw.
                macro_rules! tdz_throw {
                    () => {
                        complete!(Completion::Throw(
                            self.throw_reference("Cannot access binding before initialization")
                        ))
                    };
                }
                // A call op's whole arm. `$arg!(at, i)` yields argument `i`
                // (moved out of wherever the op keeps it); `$settle!()` runs
                // before any path that wants the arguments in the contiguous
                // canonical registers `at..at+argc`.
                macro_rules! call_op {
                    ($dst:expr, $func:expr, $this:expr, $at:expr, $argc:expr, $has_this:expr, $arg:ident, $settle:ident) => {{
                        let func_v = rd!($func);
                        let this_v = if $has_this {
                            rd!($this)
                        } else {
                            Value::Undefined
                        };
                        let r = if let Some(bf) = peek_plain_bytecode(&func_v) {
                            // Stay in this loop only when the callee would run
                            // the same copy of it (the budget and interrupt are
                            // fixed for a run, so this is nearly always true).
                            let same_loop =
                                (self.op_budget.is_some() || self.interrupt.is_some()) == COUNTING;
                            // The lean entry (`RegProto::lean`): only what
                            // the callee can use of its frame is set (a pooled
                            // frame is blank otherwise) and only what it can
                            // have touched is scrubbed when it leaves, but
                            // for the registers, which are reset on the way
                            // in to the extent the callee reads them before
                            // writing (`RegProto::entry_init`). A
                            // closure that inherits a `with` or private-name
                            // scope takes the ordinary entry, which seeds them.
                            'lean: {
                                let Some(creg) = bf.proto.get().reg.as_ref() else {
                                    break 'lean;
                                };
                                if !(creg.lean != crate::reg::LEAN_NONE
                                    && same_loop
                                    && bf.captured_with.is_empty()
                                    && bf.captured_priv_env.is_none()
                                    && self.call_depth < self.max_call_depth
                                    && !self.frame_pool.is_empty())
                                {
                                    break 'lean;
                                }
                                let direct = creg.direct_args.as_deref();
                                // The argument loads a direct call skips are
                                // paid for here (see `call_direct_reg`); a
                                // budget that cannot cover them takes the
                                // ordinary entry.
                                if let (Some(budget), Some(_)) = (self.op_budget.as_mut(), direct) {
                                    let units = u64::from(creg.direct_units);
                                    if *budget < units {
                                        break 'lean;
                                    }
                                    *budget -= units;
                                }
                                let Some(mut callee) = self.frame_pool.pop() else {
                                    break 'lean;
                                };
                                self.call_depth += 1;
                                if callee.locals.len() < REG_WINDOW {
                                    callee.locals.resize(REG_WINDOW, Value::Undefined);
                                }
                                if creg.entry_work {
                                    self.lean_entry_work(&mut callee, bf.proto.get());
                                }
                                let (at, argc) = ($at as usize, $argc as usize);
                                match direct {
                                    Some(dsts) => {
                                        for (i, dst) in dsts.iter().enumerate().take(argc) {
                                            let v = $arg!(at, i);
                                            Value::put(&mut callee.locals[*dst as usize & RM], v);
                                        }
                                        // A surplus argument is released.
                                        for i in dsts.len()..argc {
                                            drop($arg!(at, i));
                                        }
                                        if argc < dsts.len() {
                                            clear_missing_args(&mut callee.locals, &dsts[argc..]);
                                        }
                                        callee.ip = dsts.len();
                                    }
                                    None => {
                                        for i in 0..argc {
                                            callee.args.push($arg!(at, i));
                                        }
                                        callee.ip = 0;
                                    }
                                }
                                // Asked here, so that a run nobody traces
                                // makes no call to find that out.
                                // (A pooled frame's token is `None`.)
                                if self.trace_sink.is_some() {
                                    callee.trace_token = self.trace_enter(bf.proto.get());
                                }
                                callee.lean = creg.lean;
                                set_value_slot(&mut callee.this, this_v);
                                callee.func = bf;
                                // The callee value is an object handle here:
                                // let go of it without the drop-glue call.
                                drop(crate::value::Taken::new(func_v));
                                frame.ip = pc!();
                                frame.ret_dst = $dst;
                                let caller = std::mem::replace(&mut frame, callee);
                                // The caller hangs off its callee while that runs: a pooled
                                // or fresh frame has none, so nothing is dropped here.
                                std::mem::forget(frame.caller.replace(caller));
                                resumed = false;
                                if self.gc_due.get() && self.gc_block == 0 {
                                    self.gc_safepoint(&frame);
                                }
                                continue 'frame;
                            }
                            $settle!();
                            match self.call_direct_reg(
                                &mut frame, $at, $argc, bf, func_v, this_v, same_loop,
                            ) {
                                DirectCall::Done(r) => {
                                    regs = win!();
                                    r
                                }
                                DirectCall::Enter(mut callee) => {
                                    if callee.locals.len() < REG_WINDOW {
                                        callee.locals.resize(REG_WINDOW, Value::Undefined);
                                    }
                                    frame.ip = pc!();
                                    frame.ret_dst = $dst;
                                    let caller = std::mem::replace(&mut frame, callee);
                                    // The caller hangs off its callee while that runs: a pooled
                                    // or fresh frame has none, so nothing is dropped here.
                                    std::mem::forget(frame.caller.replace(caller));
                                    resumed = false;
                                    if self.gc_due.get() && self.gc_block == 0 {
                                        self.gc_safepoint(&frame);
                                    }
                                    continue 'frame;
                                }
                            }
                        } else if let Some((native, kind)) = peek_native(&func_v) {
                            // A native function reads its arguments where
                            // they lie, in the canonical registers, which
                            // are cleared once it is back.
                            $settle!();
                            drop(crate::value::Taken::new(func_v));
                            if kind == NativeKind::Other {
                                self.call_native_at(
                                    native,
                                    this_v,
                                    regs,
                                    $at as usize,
                                    $argc as usize,
                                )
                            } else {
                                self.call_builtin_at(
                                    native,
                                    kind,
                                    this_v,
                                    regs,
                                    $at as usize,
                                    $argc as usize,
                                )
                            }
                        } else {
                            // Arguments MOVE out of their (dead) canonical slots
                            // into the pooled buffer — same ownership shape as the
                            // stack path's drain.
                            $settle!();
                            let mut args = self.take_value_vec();
                            for i in $at..$at + $argc {
                                args.push(std::mem::replace(
                                    &mut regs[i as usize & RM],
                                    Value::Undefined,
                                ));
                            }
                            self.call_valuevec(func_v, this_v, args)
                        };
                        wr!($dst, tryv!(r));
                    }};
                }
                match op {
                    // Pure budget landing: its units are charged by the loop
                    // head via the cost table; the op itself runs nothing.
                    ROp::Charge => {}
                    ROp::Mov { dst, src } => wr!(*dst, rd!(*src)),
                    ROp::Await { src, .. } => {
                        let v = rd!(*src);
                        if frame.caller.is_some() {
                            // Only an async body awaits, and those are never
                            // entered in-loop (`peek_plain_bytecode`).
                            complete!(Completion::Throw(
                                self.throw_type("internal: sync function suspended")
                            ));
                        }
                        // The frame leaves whole, at its exact size (the pooled
                        // window's unused tail is not part of a suspended frame,
                        // so an image of it does not depend on the pool).
                        frame.ip = pc!();
                        frame.locals.truncate(reg.num_regs as usize);
                        return Flow::Suspend(Suspension {
                            frame,
                            kind: SuspendKind::Await(v),
                        });
                    }
                    ROp::Const { dst, idx } => wr!(*dst, const_of(consts, *idx)),
                    ROp::Undef { dst } => wr!(*dst, Value::Undefined),
                    ROp::Null { dst } => wr!(*dst, Value::Null),
                    ROp::Bool { dst, v } => wr!(*dst, Value::Bool(*v)),
                    ROp::Hole { dst } => wr!(*dst, Value::Hole),
                    ROp::This { dst } => wr!(*dst, frame.this.clone()),
                    ROp::NewTarget { dst } => wr!(*dst, frame.new_target.clone()),
                    ROp::Arg { dst, idx } => {
                        let v = match frame.args.get(*idx as usize) {
                            Some(v) => v.clone(),
                            None => Value::Undefined,
                        };
                        wr!(*dst, v);
                    }
                    ROp::TdzCheck { src } => {
                        if matches!(regs[*src as usize & RM], Value::Uninitialized) {
                            tdz_throw!();
                        }
                    }
                    ROp::StoreLocalChecked { local, src } => {
                        let v = rd!(*src);
                        let slot = &mut regs[*local as usize & RM];
                        if matches!(slot, Value::Uninitialized) {
                            tdz_throw!();
                        }
                        Value::put(slot, v);
                    }
                    ROp::InitLocalTdz { local } => wr!(*local, Value::Uninitialized),
                    // The loop counter: a Number steps in place.
                    ROp::IncLocal { local, dec }
                        if matches!(regs[*local as usize & RM], Value::Number(_)) =>
                    {
                        if let Value::Number(n) = &mut regs[*local as usize & RM] {
                            *n += if *dec { -1.0 } else { 1.0 };
                        }
                    }
                    ROp::IncLocal { local, dec } => {
                        let v = rd!(*local);
                        if matches!(v, Value::Uninitialized) {
                            tdz_throw!();
                        }
                        // ToNumeric may run user code, but a localized binding is
                        // reachable only from this frame, so read-coerce-write is
                        // exactly the unfused sequence.
                        let n = tryv!(self.to_numeric(&v));
                        let r = tryv!(
                            self.unary_arith(n, if *dec { UnaryKind::Dec } else { UnaryKind::Inc })
                        );
                        wr!(*local, r);
                    }
                    ROp::LoadCell { dst, cell } => {
                        // The TDZ marker is looked for in the cell, before
                        // the copy: the value then goes from the cell to the
                        // register without a stop on the stack to be tested.
                        let slot = frame.cells[*cell as usize].borrow();
                        if matches!(*slot, Value::Uninitialized) {
                            drop(slot);
                            tdz_throw!();
                        }
                        Value::put_clone(&mut regs[*dst as usize & RM], &slot);
                    }
                    ROp::StoreCell { cell, src } => {
                        let v = rd!(*src);
                        Value::put(&mut frame.cells[*cell as usize].borrow_mut(), v);
                    }
                    ROp::LoadUpvalue { dst, idx } => {
                        // As `LoadCell`: test in the cell, then copy.
                        let slot = frame.func.upvalues[*idx as usize].borrow();
                        if matches!(*slot, Value::Uninitialized) {
                            drop(slot);
                            tdz_throw!();
                        }
                        Value::put_clone(&mut regs[*dst as usize & RM], &slot);
                    }
                    // Upvalue writes are as frequent as the closures that
                    // keep their state in a captured binding (a module's
                    // `let` counters and flags): done here rather than in
                    // `rstep_cold`, whose call costs more than the write.
                    ROp::StoreUpvalue { idx, src } => {
                        let v = rd!(*src);
                        Value::put(&mut frame.func.upvalues[*idx as usize].borrow_mut(), v);
                    }
                    ROp::StoreUpvalueChecked { idx, src } => {
                        let v = rd!(*src);
                        let mut slot = frame.func.upvalues[*idx as usize].borrow_mut();
                        if matches!(*slot, Value::Uninitialized) {
                            drop(slot);
                            drop(crate::value::Taken::new(v));
                            tdz_throw!();
                        }
                        Value::put(&mut slot, v);
                    }
                    ROp::LoadGlobal { dst, name, ic } => {
                        let name = Self::const_name_proto(proto, *name);
                        let v = tryv!(self.ic_load_global(name, reg.ic.get(*ic as usize)));
                        wr!(*dst, v);
                    }
                    ROp::Add { dst, a, b } => {
                        let r = tryv!(self.op_add(rd!(*a), rd!(*b)));
                        wr!(*dst, r);
                    }
                    ROp::AddK { dst, a, konst } => {
                        let b = Self::const_of(consts, *konst);
                        let r = tryv!(self.op_add(rd!(*a), b));
                        wr!(*dst, r);
                    }
                    ROp::Arith { kind, dst, a, b } => {
                        // Number × Number inline (the generic `arith` call is the
                        // BigInt/coercion path).
                        // Peeked in place: two Numbers need neither a copy out of
                        // the registers nor a release afterwards. (A consumed
                        // temp then keeps its dead Number instead of being
                        // reset — nothing reads a dead register.)
                        let fast = match (&regs[*a as usize & RM], &regs[*b as usize & RM]) {
                            (Value::Number(x), Value::Number(y)) => {
                                Some(number_arith_raw(*x, *y, *kind))
                            }
                            _ => None,
                        };
                        let r = match fast {
                            Some(n) => Value::Number(n),
                            None => {
                                let (a, b) = (rd!(*a), rd!(*b));
                                tryv!(self.arith(a, b, *kind))
                            }
                        };
                        wr!(*dst, r);
                    }
                    ROp::ArithK {
                        kind,
                        dst,
                        a,
                        konst,
                    } => {
                        // A Number constant is read straight off the const table
                        // (no `Value` materialization) when the operand is a
                        // Number — the `i % 7`, `i & 1023`, `x * 3` idioms.
                        let fast = match (&regs[*a as usize & RM], &consts[*konst as usize]) {
                            (Value::Number(x), Const::Number(k)) => {
                                Some(number_arith_raw(*x, *k, *kind))
                            }
                            _ => None,
                        };
                        let r = match fast {
                            Some(n) => Value::Number(n),
                            None => {
                                let a = rd!(*a);
                                let b = const_of(consts, *konst);
                                tryv!(self.arith(a, b, *kind))
                            }
                        };
                        wr!(*dst, r);
                    }
                    ROp::AddCellK { dst, cell, konst } => {
                        let a = frame.cells[*cell as usize].borrow().clone();
                        if matches!(a, Value::Uninitialized) {
                            tdz_throw!();
                        }
                        let b = Self::const_of(consts, *konst);
                        let r = tryv!(self.op_add(a, b));
                        wr!(*dst, r);
                    }
                    ROp::ArithCellK {
                        kind,
                        dst,
                        cell,
                        konst,
                    } => {
                        let a = frame.cells[*cell as usize].borrow().clone();
                        if matches!(a, Value::Uninitialized) {
                            tdz_throw!();
                        }
                        let b = Self::const_of(consts, *konst);
                        let r = tryv!(self.arith(a, b, *kind));
                        wr!(*dst, r);
                    }
                    // `!x` and `typeof x` only look at the operand.
                    ROp::Unary {
                        kind: RUnary::Not,
                        dst,
                        src,
                    } => {
                        let taken;
                        let v: &Value = rref!(*src, taken);
                        let r = Value::Bool(!self.to_boolean(v));
                        wr!(*dst, r);
                    }
                    ROp::Unary {
                        kind: RUnary::Typeof,
                        dst,
                        src,
                    } => {
                        let taken;
                        let v: &Value = rref!(*src, taken);
                        let r = v.typeof_value();
                        wr!(*dst, r);
                    }
                    ROp::Unary { kind, dst, src } => {
                        let a = rd!(*src);
                        let r = match kind {
                            RUnary::Neg => tryv!(self.unary_arith(a, UnaryKind::Neg)),
                            // ToNumber throws TypeError for BigInt (unary + is
                            // invalid on it).
                            RUnary::Pos => Value::Number(tryv!(self.to_number(&a))),
                            // A Number is already numeric: ToNumeric is the
                            // identity and `++`/`--` is one add — skip the
                            // ToPrimitive/ToNumber round-trip for the common
                            // counter case.
                            RUnary::ToNumeric => match a {
                                Value::Number(_) => a,
                                _ => tryv!(self.to_numeric(&a)),
                            },
                            RUnary::Inc => match a {
                                Value::Number(n) => Value::Number(n + 1.0),
                                _ => tryv!(self.unary_arith(a, UnaryKind::Inc)),
                            },
                            RUnary::Dec => match a {
                                Value::Number(n) => Value::Number(n - 1.0),
                                _ => tryv!(self.unary_arith(a, UnaryKind::Dec)),
                            },
                            RUnary::BitNot => tryv!(self.unary_arith(a, UnaryKind::BitNot)),
                            RUnary::Not => Value::Bool(!self.to_boolean(&a)),
                            RUnary::Typeof => a.typeof_value(),
                            RUnary::ToStr => Value::String(tryv!(self.to_js_string(&a))),
                            RUnary::ToKey => match tryv!(self.to_property_key(&a)) {
                                PropertyKey::Str(s) => Value::String(s),
                                PropertyKey::Sym(s) => Value::Symbol(s),
                            },
                        };
                        wr!(*dst, r);
                    }
                    // Compare/branch operands are borrowed from the register
                    // file, not cloned out of it (`rd!` is an `Rc` round-trip
                    // per operand per iteration on string/object values).
                    // `frame` is a local distinct from `self`, and nested user
                    // code (a `valueOf` inside `cmp_values`) runs in its own
                    // frames — it can reach this frame's CELLS, never its
                    // locals — so the borrows are sound.
                    ROp::Cmp { cmp, dst, a, b } => {
                        let r = match (&regs[*a as usize & RM], &regs[*b as usize & RM]) {
                            (Value::Number(x), Value::Number(y)) => cmp_numbers(*cmp, *x, *y),
                            (x, y) => tryv!(self.cmp_values(*cmp, x, y)),
                        };
                        wr!(*dst, Value::Bool(r));
                    }
                    // ---- control flow ----
                    ROp::LoopKernel { kernel, base } => {
                        // Kernels stay OFF under an op budget (per-op accounting
                        // is observable) — fall through to the fallback twin,
                        // exactly the stack tier's policy.
                        if self.op_budget.is_none() {
                            let step = self.run_kernel_op_reg(&mut frame, *kernel, *base);
                            regs = win!();
                            match tryv!(step) {
                                KStep::Declined => {}
                                KStep::Resume(sip) => {
                                    let at = reg
                                        .kernel_resume
                                        .binary_search_by_key(&sip, |e| e.0)
                                        .expect("kernel exits resume only at mapped labels");
                                    ops = code[reg.kernel_resume[at].1 as usize..].iter();
                                }
                            }
                        }
                    }
                    ROp::Jmp { target } => jump!(*target),
                    ROp::BrTrue { src, target } => {
                        if self.to_boolean(&regs[*src as usize & RM]) {
                            jump!(*target);
                        }
                    }
                    ROp::BrFalse { src, target } => {
                        if !self.to_boolean(&regs[*src as usize & RM]) {
                            jump!(*target);
                        }
                    }
                    ROp::BrFalsyKeep { src, target } => {
                        if !self.to_boolean(&regs[*src as usize & RM]) {
                            jump!(*target);
                        }
                    }
                    ROp::BrTruthyKeep { src, target } => {
                        if self.to_boolean(&regs[*src as usize & RM]) {
                            jump!(*target);
                        }
                    }
                    ROp::BrNotNullishKeep { src, target } => {
                        if !regs[*src as usize & RM].is_nullish() {
                            jump!(*target);
                        }
                    }
                    ROp::BrNullishUndef { reg, target } => {
                        if regs[*reg as usize & RM].is_nullish() {
                            // An optional chain short-circuits to `undefined` even
                            // when the base was `null`.
                            regs[*reg as usize & RM] = Value::Undefined;
                            jump!(*target);
                        }
                    }
                    ROp::CmpBr {
                        cmp,
                        a,
                        b,
                        if_true,
                        target,
                    } => {
                        let r = match (&regs[*a as usize & RM], &regs[*b as usize & RM]) {
                            (Value::Number(x), Value::Number(y)) => cmp_numbers(*cmp, *x, *y),
                            (x, y) => tryv!(self.cmp_values(*cmp, x, y)),
                        };
                        if r == *if_true {
                            jump!(*target);
                        }
                    }
                    ROp::CmpK { cmp, dst, a, konst } => {
                        let r =
                            tryv!(self.cmp_const(*cmp, &regs[*a as usize & RM], consts, *konst));
                        wr!(*dst, Value::Bool(r));
                    }
                    ROp::CmpNil { cmp, dst, a, undef } => {
                        let r = tryv!(self.cmp_nil(*cmp, &regs[*a as usize & RM], *undef));
                        wr!(*dst, Value::Bool(r));
                    }
                    ROp::CmpBrNil {
                        cmp,
                        a,
                        undef,
                        if_true,
                        target,
                    } => {
                        let r = tryv!(self.cmp_nil(*cmp, &regs[*a as usize & RM], *undef));
                        if r == *if_true {
                            jump!(*target);
                        }
                    }
                    ROp::RetUndef => {
                        if frame.handlers.is_empty() {
                            ret!(Value::Undefined);
                        }
                        complete!(Completion::Return(Value::Undefined));
                    }
                    ROp::CmpBrK {
                        cmp,
                        a,
                        konst,
                        if_true,
                        target,
                    } => {
                        // Strict (in)equality against a string or Number
                        // constant is decided against the const table directly
                        // — no `Value` materialized (an `Rc` bump + release per
                        // compare for a string constant, e.g. `k === "id"` on
                        // every for-in step).
                        let r = match (*cmp, &regs[*a as usize & RM], &consts[*konst as usize]) {
                            (CmpOp::StrictEq, Value::String(x), Const::String(k)) => x == k,
                            (CmpOp::StrictNe, Value::String(x), Const::String(k)) => x != k,
                            (c, Value::Number(x), Const::Number(k)) => cmp_numbers(c, *x, *k),
                            (CmpOp::StrictEq, Value::String(_), Const::Number(_))
                            | (CmpOp::StrictEq, Value::Number(_), Const::String(_)) => false,
                            (CmpOp::StrictNe, Value::String(_), Const::Number(_))
                            | (CmpOp::StrictNe, Value::Number(_), Const::String(_)) => true,
                            _ => {
                                let b = const_of(consts, *konst);
                                tryv!(self.cmp_values(*cmp, &regs[*a as usize & RM], &b))
                            }
                        };
                        if r == *if_true {
                            jump!(*target);
                        }
                    }
                    ROp::Switch { a, table } => {
                        // The lookup is out of line: this arm adds a call
                        // and a jump to the loop, not a table walk.
                        let arm = switch_arm(
                            &reg.switches[*table as usize],
                            &regs[*a as usize & RM],
                            consts,
                        );
                        // The compares this op stands for past the first are
                        // charged here, with the same hard check the loop
                        // head makes for the first.
                        if COUNTING && arm.units != 0 {
                            if let Some(budget) = self.op_budget.as_mut() {
                                let units = u64::from(arm.units);
                                if *budget < units {
                                    *budget = 0;
                                    self.throw_pos = reg.pos.get(pc!() - 1).copied();
                                    done!(Flow::Throw(
                                        self.throw_range("execution budget exceeded")
                                    ));
                                }
                                *budget -= units;
                            }
                        }
                        jump!(arm.target);
                    }
                    ROp::TypeofBr {
                        src,
                        tag,
                        br_on_eq,
                        target,
                    } => {
                        // Total: `typeof` never throws, and the tag is one of
                        // the eight names `Value::type_of` returns, so this is
                        // the unmaterialized compare, decided by value kind.
                        if tag.matches(&regs[*src as usize & RM]) == *br_on_eq {
                            jump!(*target);
                        }
                    }
                    ROp::CmpBrCellK {
                        cmp,
                        cell,
                        konst,
                        if_true,
                        target,
                    } => {
                        let a = frame.cells[*cell as usize].borrow().clone();
                        if matches!(a, Value::Uninitialized) {
                            tdz_throw!();
                        }
                        let b = Self::const_of(consts, *konst);
                        if tryv!(self.cmp_values(*cmp, &a, &b)) == *if_true {
                            jump!(*target);
                        }
                    }
                    // ---- property access ----
                    // The cached own-property read, done in the guard: the
                    // receiver is an ordinary object still at the shape this
                    // site resolved, so the value at the cached slot is
                    // cloned straight into the destination register. Any
                    // other case leaves the registers untouched and takes
                    // the arm below.
                    ROp::GetProp { dst, obj, ic, .. }
                        if {
                            let oi = *obj as usize;
                            let mut hit = false;
                            if let (Value::Object(o), Some(site)) =
                                (&regs[oi & RM], reg.ic.get(*ic as usize))
                            {
                                let o = *o;
                                let d = *dst as usize & RM;
                                let b = o.borrow();
                                if matches!(b.internal, Internal::Ordinary)
                                    && b.own_shape().is_some_and(|s| site.own_is(s))
                                {
                                    if let Some(PropertyKind::Data { value, .. }) =
                                        b.own_kind_at(site.own_slot.get() as usize)
                                    {
                                        // A consumed temp is left `undefined`,
                                        // as `rref!` leaves it.
                                        if oi & crate::reg::TAKE as usize != 0 && oi & RM != d {
                                            Value::put(&mut regs[oi & RM], Value::Undefined);
                                        }
                                        Value::put_clone(&mut regs[d], value);
                                        hit = true;
                                    }
                                }
                                // The site's own cached shape does not
                                // answer: its polymorphic entries are asked
                                // next, before the general path, and store a
                                // plain-value answer straight into the
                                // destination.
                                if !hit {
                                    drop(b);
                                    let consumed =
                                        if oi & crate::reg::TAKE as usize != 0 && oi & RM != d {
                                            oi & RM
                                        } else {
                                            usize::MAX
                                        };
                                    hit = crate::ic::first_entry_into(
                                        o,
                                        site,
                                        &mut regs[..],
                                        d,
                                        consumed,
                                    );
                                }
                            } else if let Some(site) = reg.ic.get(*ic as usize) {
                                // A primitive receiver (`str.slice`,
                                // `n.toFixed`): its lookup starts at the
                                // wrapper prototype, and the site's
                                // polymorphic entries were filled from that
                                // same start (`Vm::lookup_start`), so they
                                // are asked here just as `ic_get_prop` would
                                // ask them. Only a plain value is stored; a
                                // getter (called with the primitive as
                                // `this`), `str.length` (never cached in the
                                // entries) and every miss take the arm below.
                                let start = match &regs[oi & RM] {
                                    Value::String(_) => Some(self.realm.string_proto),
                                    Value::Number(_) => Some(self.realm.number_proto),
                                    Value::Bool(_) => Some(self.realm.boolean_proto),
                                    _ => None,
                                };
                                if let (Some(start), Some(_)) = (start, site.poly()) {
                                    let d = *dst as usize & RM;
                                    let consumed =
                                        if oi & crate::reg::TAKE as usize != 0 && oi & RM != d {
                                            oi & RM
                                        } else {
                                            usize::MAX
                                        };
                                    hit = crate::ic::first_entry_into(
                                        start,
                                        site,
                                        &mut regs[..],
                                        d,
                                        consumed,
                                    );
                                }
                            }
                            hit
                        } => {}
                    ROp::GetProp { dst, obj, name, ic } => {
                        // Receiver and name by REFERENCE: a live register is
                        // read in place and the name straight off the const
                        // table — no `Rc` bump/release pair for either per
                        // access. A dying temp still moves out (its release
                        // is the op's).
                        let taken;
                        let obj_ref: &Value = rref!(*obj, taken);
                        let site = reg.ic.get(*ic as usize);
                        // The guard above already found that neither the
                        // site's own cached shape nor its polymorphic entries
                        // answer with a plain value.
                        let v = match &consts[*name as usize] {
                            Const::String(n) => tryv!(self.ic_get_prop(obj_ref, n, site)),
                            _ => tryv!(self.ic_get_prop(obj_ref, &JsString::new(""), site)),
                        };
                        wr!(*dst, v);
                    }
                    ROp::SetProp {
                        dst,
                        obj,
                        name,
                        src,
                        ic,
                    } => {
                        let value = rd!(*src);
                        let taken;
                        let obj_ref: &Value = rref!(*obj, taken);
                        let site = reg.ic.get(*ic as usize);
                        let v = if site.is_some_and(|ic| ic_own_store(obj_ref, ic, &value)) {
                            value
                        } else {
                            let strict = proto.is_strict;
                            match &consts[*name as usize] {
                                Const::String(n) => {
                                    tryv!(self.ic_set_prop(obj_ref, n, value, strict, site))
                                }
                                _ => tryv!(self.ic_set_prop(
                                    obj_ref,
                                    &JsString::new(""),
                                    value,
                                    strict,
                                    site
                                )),
                            }
                        };
                        wr!(*dst, v);
                    }
                    // `a[i]` on a dense array with an integral index, done in
                    // the guard for the same reason as the cached property
                    // read above: the element is cloned straight into the
                    // destination register. The conditions are those of
                    // `elem_get`'s first fast path; anything else takes the
                    // arm below with the registers untouched.
                    ROp::GetElem { dst, obj, key }
                        if {
                            let (oi, ki) = (*obj as usize, *key as usize);
                            let mut hit = false;
                            if let (Value::Object(o), Value::Number(n)) =
                                (&regs[oi & RM], &regs[ki & RM])
                            {
                                let (o, n) = (*o, *n);
                                if let Some(iu) = dense_index(n) {
                                    let b = o.borrow();
                                    if let Internal::Array(arr) = &b.internal {
                                        if b.own_is_empty() {
                                            if let Some(v) = arr.get(iu) {
                                                if !matches!(v, Value::Hole) {
                                                    let d = *dst as usize & RM;
                                                    let take = crate::reg::TAKE as usize;
                                                    if oi & take != 0 && oi & RM != d {
                                                        Value::put(
                                                            &mut regs[oi & RM],
                                                            Value::Undefined,
                                                        );
                                                    }
                                                    if ki & take != 0 && ki & RM != d {
                                                        Value::put(
                                                            &mut regs[ki & RM],
                                                            Value::Undefined,
                                                        );
                                                    }
                                                    Value::put_clone(&mut regs[d], v);
                                                    hit = true;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            hit
                        } => {}
                    ROp::GetElem { dst, obj, key } => {
                        let (taken_o, taken_k);
                        let (obj_ref, key_ref) = rref2!(*obj, *key, taken_o, taken_k);
                        let v = tryv!(self.elem_get(obj_ref, key_ref));
                        wr!(*dst, v);
                    }
                    // `a[i] = v` over an existing element of a dense array:
                    // `elem_set`'s first fast path, with the value written
                    // from its register into the element and the result
                    // register directly.
                    ROp::SetElem { dst, obj, key, src }
                        if {
                            let (oi, ki, si) = (*obj as usize, *key as usize, *src as usize);
                            let mut hit = false;
                            if let (Value::Object(o), Value::Number(n)) =
                                (&regs[oi & RM], &regs[ki & RM])
                            {
                                let (o, n) = (*o, *n);
                                if let Some(iu) = dense_index(n) {
                                    if let Ok(mut b) = o.0.cell.try_borrow_mut() {
                                        if b.own_is_empty() {
                                            if let Internal::Array(arr) = &mut b.internal {
                                                if let Some(slot) = arr.get_mut(iu) {
                                                    if !matches!(slot, Value::Hole) {
                                                        Value::put(slot, regs[si & RM].clone());
                                                        let d = *dst as usize & RM;
                                                        let take = crate::reg::TAKE as usize;
                                                        if si & RM != d {
                                                            let v = regs[si & RM].clone();
                                                            Value::put(&mut regs[d], v);
                                                        }
                                                        for i in [oi, ki, si] {
                                                            if i & take != 0 && i & RM != d {
                                                                Value::put(
                                                                    &mut regs[i & RM],
                                                                    Value::Undefined,
                                                                );
                                                            }
                                                        }
                                                        hit = true;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            hit
                        } => {}
                    ROp::SetElem { dst, obj, key, src } => {
                        let value = rd!(*src);
                        let (taken_o, taken_k);
                        let (obj_ref, key_ref) = rref2!(*obj, *key, taken_o, taken_k);
                        let v = tryv!(self.elem_set(obj_ref, key_ref, value, proto.is_strict));
                        wr!(*dst, v);
                    }
                    // ---- calls ----
                    ROp::Call {
                        dst,
                        func,
                        this,
                        at,
                        argc,
                        has_this,
                    } => {
                        macro_rules! arg {
                            ($at:expr, $i:expr) => {
                                std::mem::replace(&mut regs[($at + $i) & RM], Value::Undefined)
                            };
                        }
                        macro_rules! settle {
                            () => {};
                        }
                        call_op!(*dst, *func, *this, *at, *argc, *has_this, arg, settle)
                    }
                    ROp::CallRegs {
                        dst,
                        func,
                        this,
                        at,
                        args,
                        argc_this,
                    } => {
                        let argc = u16::from(*argc_this & 0x7f);
                        let has_this = *argc_this & 0x80 != 0;
                        macro_rules! arg {
                            ($at:expr, $i:expr) => {{
                                let _ = $at;
                                rd!(args[$i])
                            }};
                        }
                        // What the argument moves this op stands for did, in
                        // their order.
                        macro_rules! settle {
                            () => {
                                for (i, a) in args.iter().enumerate().take(argc as usize) {
                                    let v = rd!(*a);
                                    wr!(*at as usize + i, v);
                                }
                            };
                        }
                        call_op!(*dst, *func, *this, *at, argc, has_this, arg, settle)
                    }
                    ROp::New {
                        dst,
                        ctor,
                        at,
                        argc,
                    } => {
                        let ctor_v = rd!(*ctor);
                        // A ZERO-arg window's `at` may sit one past the register
                        // file (nothing was ever materialized there, so the
                        // emitter never grew it): slicing would panic on the
                        // out-of-range START even though the range is empty.
                        let args = if *argc == 0 {
                            &[]
                        } else {
                            &regs[*at as usize..(*at + *argc) as usize]
                        };
                        let v = tryv!(self.construct(&ctor_v, args, &ctor_v));
                        wr!(*dst, v);
                    }
                    ROp::InlineCall { func, site, fail } => {
                        if !COUNTING
                            && self.call_depth < self.max_call_depth
                            && self.trace_sink.is_none()
                            && frame.with_scope.is_empty()
                            && inline_guard(
                                reg.inlines.get(*site as usize),
                                &regs[*func as usize & RM],
                                &frame.func,
                                &frame.cells,
                            )
                        {
                            self.call_depth += 1;
                        } else {
                            ops = code[*fail as usize..].iter();
                        }
                    }
                    ROp::InlineCallUp {
                        func,
                        idx,
                        site,
                        fail,
                    } => {
                        let cell = &frame.func.upvalues[*idx as usize];
                        if !COUNTING
                            && self.call_depth < self.max_call_depth
                            && self.trace_sink.is_none()
                            && frame.with_scope.is_empty()
                            && inline_guard(
                                reg.inlines.get(*site as usize),
                                &cell.borrow(),
                                &frame.func,
                                &frame.cells,
                            )
                        {
                            self.call_depth += 1;
                        } else {
                            // The `LoadUpvalue` the guard stood in for.
                            let slot = cell.borrow();
                            if matches!(*slot, Value::Uninitialized) {
                                drop(slot);
                                tdz_throw!();
                            }
                            Value::put_clone(&mut regs[*func as usize & RM], &slot);
                            ops = code[*fail as usize..].iter();
                        }
                    }
                    ROp::InlineRet { dst, src, target } => {
                        self.call_depth -= 1;
                        wr!(*dst, rd!(*src));
                        ops = code[*target as usize..].iter();
                    }
                    ROp::InlineRetUndef { dst, target } => {
                        self.call_depth -= 1;
                        wr!(*dst, Value::Undefined);
                        ops = code[*target as usize..].iter();
                    }
                    ROp::InlineLeave { target } => {
                        self.call_depth -= 1;
                        ops = code[*target as usize..].iter();
                    }
                    ROp::InlineExit { site, pc, target } => {
                        // The copy becomes the call: its callee's frame
                        // runs on from here, at the call level the guard
                        // entered, and the caller waits under it.
                        let callee = self.inline_exit(&mut frame, reg, *site, *pc);
                        frame.ip = *target as usize;
                        let caller = std::mem::replace(&mut frame, callee);
                        std::mem::forget(frame.caller.replace(caller));
                        resumed = false;
                        if self.gc_due.get() && self.gc_block == 0 {
                            self.gc_safepoint(&frame);
                        }
                        continue 'frame;
                    }
                    ROp::InlineNew {
                        func,
                        this,
                        site,
                        fail,
                    } => {
                        let made = if COUNTING {
                            None
                        } else {
                            self.inline_new_this(
                                reg.inlines.get(*site as usize),
                                &regs[*func as usize & RM],
                                &frame.func,
                                &frame.cells,
                                frame.with_scope.is_empty(),
                            )
                        };
                        match made {
                            Some(t) => {
                                self.call_depth += 1;
                                wr!(*this, t);
                            }
                            None => ops = code[*fail as usize..].iter(),
                        }
                    }
                    ROp::InlineRetNew {
                        dst,
                        src,
                        this,
                        target,
                    } => {
                        self.call_depth -= 1;
                        let v = rd!(*src);
                        let v = if matches!(v, Value::Object(_)) {
                            v
                        } else {
                            rd!(*this)
                        };
                        wr!(*dst, v);
                        ops = code[*target as usize..].iter();
                    }
                    ROp::Ret { src } => {
                        // `rd!` honors the translator's consume marker: `return x`
                        // of a LOCAL clones (an enclosing `finally` can still read
                        // `x`), while a dying temp moves out. The unconditional
                        // replace this fixes cleared locals a `finally` observed.
                        let v = rd!(*src);
                        // Route through any enclosing `finally` blocks (mirror of
                        // `Op::Return`); the no-handler fast path returns directly.
                        if frame.handlers.is_empty() {
                            ret!(v);
                        }
                        complete!(Completion::Return(v));
                    }
                    ROp::RetCompletion => {
                        let v = frame.completion.clone();
                        if frame.handlers.is_empty() {
                            ret!(v);
                        }
                        complete!(Completion::Return(v));
                    }
                    ROp::Throw { src } => {
                        // Same consume-marker discipline as `Ret`: `throw y` of a
                        // local must leave `y` readable in the `catch`/`finally`.
                        let v = rd!(*src);
                        complete!(Completion::Throw(v));
                    }
                    // ---- exceptions / completions ----
                    ROp::PushTryHandler {
                        catch,
                        finally,
                        depth,
                    } => {
                        frame.handlers.push(TryHandler {
                            catch_ip: if *catch == u32::MAX {
                                None
                            } else {
                                Some(*catch)
                            },
                            finally_ip: if *finally == u32::MAX {
                                None
                            } else {
                                Some(*finally)
                            },
                            // Register mode: the CANONICAL operand depth (the
                            // register file holds `num_locals + depth` live slots).
                            stack_depth: *depth as usize,
                            with_depth: frame.with_scope.len(),
                            priv_env: frame.priv_env.clone(),
                            delegation: false,
                            delegation_return_ip: None,
                            finally_parks_depth: frame.finally_parks.len(),
                        });
                    }
                    ROp::PopTryHandler => {
                        frame.handlers.pop();
                    }
                    ROp::CompletionJump { target, boundary } => {
                        complete!(Completion::Jump {
                            target: *target,
                            boundary: *boundary,
                        });
                    }
                    ROp::EnterFinally => {
                        let parked = frame.pending_completion.take();
                        frame.finally_parks.push(parked);
                    }
                    ROp::EndFinally => {
                        // Resume this REGION's parked non-local completion; the
                        // normal path (nothing parked) falls through.
                        if let Some(c) = frame.finally_parks.pop().flatten() {
                            complete!(c);
                        }
                    }
                    ROp::Closure { dst, idx } => {
                        let f = tryv!(self.closure_from_const(&frame, *idx));
                        regs = win!();
                        wr!(*dst, f);
                    }
                    // The for-in trio and the object-literal template are glue-
                    // code HOT ops (every `for (k in rec)` iteration, every
                    // `{...}` literal in a helper): their bodies are one helper
                    // call each, so they add nothing to this frame's locals, and
                    // routing them through `rstep_cold` cost a second dispatch
                    // plus the cold function's prologue per op — ~5% of an
                    // object-glue workload's instructions.
                    ROp::ForInEnumerate { dst, src } => {
                        let v = rd!(*src);
                        let idx = tryv!(self.for_in_enumerate(&mut frame, &v));
                        regs = win!();
                        wr!(*dst, idx);
                    }
                    ROp::ForInNext { dst } => {
                        let (k, more) = self.for_in_next(&mut frame);
                        regs = win!();
                        wr!(*dst, k);
                        wr!(*dst + 1, more);
                    }
                    ROp::ForInPop => {
                        if let Some((keys, ..)) = frame.enumerators.pop() {
                            self.park_forin_vec(keys);
                        }
                        self.forin_hint.set(None);
                    }
                    ROp::NewObjectTpl { dst, at, n, tpl } => {
                        let obj = self.new_object_from_tpl_at(&mut frame, *at, *n, *tpl);
                        regs = win!();
                        wr!(*dst, Value::Object(obj));
                    }
                    // Everything rarer runs through the cold arm, keeping this
                    // loop's native stack frame small (same split — and same
                    // reason — as `step`/`step_cold`).
                    // Named one by one, not `_`: with every variant accounted for
                    // the dispatch needs no range check on the opcode ahead of
                    // its jump table.
                    cold @ (ROp::RestArgs { .. }
                    | ROp::Arguments { .. }
                    | ROp::ArgsLength { .. }
                    | ROp::ArgsGet { .. }
                    | ROp::BindThisSloppy { .. }
                    | ROp::StoreCellChecked { .. }
                    | ROp::InitCell { .. }
                    | ROp::InitCellTdz { .. }
                    | ROp::IncCell { .. }
                    | ROp::LoadCellInit { .. }
                    | ROp::StoreGlobal { .. }
                    | ROp::LoadGlobalTypeof { .. }
                    | ROp::DeclareGlobal { .. }
                    | ROp::CanDeclareGlobalFunc { .. }
                    | ROp::DefineGlobalFunc { .. }
                    | ROp::InstanceOf { .. }
                    | ROp::DelProp { .. }
                    | ROp::DelElem { .. }
                    | ROp::HasProp { .. }
                    | ROp::CallSpread { .. }
                    | ROp::NewSpread { .. }
                    | ROp::ThrowConstAssign
                    | ROp::NewObject { .. }
                    | ROp::NewArray { .. }
                    | ROp::ArraySpread { .. }
                    | ROp::DefineProp { .. }
                    | ROp::SetHomeObject { .. }
                    | ROp::ObjectSpread { .. }
                    | ROp::CopyDataPropsExcept { .. }
                    | ROp::GetTemplateObject { .. }
                    | ROp::NewRegExp { .. }
                    | ROp::ConcatStrings { .. }
                    | ROp::RequireObjectCoercible { .. }
                    | ROp::RequireCoercible { .. }
                    | ROp::RequireIterResult { .. }
                    | ROp::SetFunctionNameFromKey { .. }
                    | ROp::SetProtoFromLiteral { .. }
                    | ROp::GetIterator { .. }
                    | ROp::IterNext { .. }
                    | ROp::IterStepValue { .. }
                    | ROp::IteratorClose { .. }) => {
                        tryv!(self.rstep_cold(&mut frame, reg, proto, cold));
                        regs = win!();
                    }
                }
            }
        }
    }

    /// Register-mode mirror of [`Vm::do_completion`]: walk the frame's
    /// try-handlers with a pending completion. "Truncate the operand stack"
    /// becomes "clear the canonical registers above the handler's recorded
    /// depth" (value-lifetime parity with the stack machine's truncate), and
    /// the exception lands in `canon(depth)` — exactly where the catch
    /// label's register state expects it. The delegation arms cannot occur:
    /// generators never carry register programs.
    #[inline(never)]
    fn reg_do_completion(
        &mut self,
        frame: &mut Frame,
        num_locals: usize,
        comp: Completion,
        throw_pos: Option<u32>,
    ) -> Result<RegCtl, Value> {
        // A throw from a call body expanded in place leaves that call here:
        // the callee's frame goes on the trace, and the throw is this
        // frame's from the call.
        let throw_pos = match throw_pos {
            Some(p) if p & crate::reg::INLINE_POS != 0 => self.leave_inline(frame, &comp, p),
            p => p,
        };
        // Original-site attribution: a `finally` may park this throw and
        // re-raise it from a later op, so remember where it really started.
        if frame.unwind_pos.is_none() && matches!(comp, Completion::Throw(_)) {
            frame.unwind_pos = throw_pos;
        }
        let boundary = match &comp {
            Completion::Jump { boundary, .. } => *boundary as usize,
            _ => 0,
        };
        debug_assert!(!frame.skip_delegation_throw);
        while frame.handlers.len() > boundary {
            let h = frame.handlers.pop().unwrap();
            debug_assert!(!h.delegation && h.delegation_return_ip.is_none());
            let base = num_locals + h.stack_depth;
            for slot in frame.locals[base..].iter_mut() {
                *slot = Value::Undefined;
            }
            // Discard any `with` environments entered after this handler and
            // restore the private-environment chain (both constant in
            // register frames today — the ops that change them decline
            // translation — but kept for exactness).
            frame.with_scope.truncate(h.with_depth);
            frame.priv_env = h.priv_env.clone();
            frame.finally_parks.truncate(h.finally_parks_depth);
            if let Completion::Throw(err) = &comp {
                if let Some(catch_ip) = h.catch_ip {
                    frame.locals[base] = err.clone();
                    frame.unwind_pos = None;
                    return Ok(RegCtl::Jump(catch_ip as usize));
                }
            }
            if let Some(finally_ip) = h.finally_ip {
                frame.pending_completion = Some(comp);
                return Ok(RegCtl::Jump(finally_ip as usize));
            }
        }
        match comp {
            Completion::Return(v) => Ok(RegCtl::Return(v)),
            Completion::Throw(e) => Err(e),
            Completion::Jump { target, .. } => Ok(RegCtl::Jump(target as usize)),
        }
    }

    /// Leave the expanded call whose body op at position entry `p` (an
    /// `INLINE_POS` mark) threw: the call level it entered ends, the
    /// callee's activation is added to the trace at its own position, and
    /// the caller's position is the call's.
    #[cold]
    #[inline(never)]
    fn leave_inline(&mut self, frame: &Frame, comp: &Completion, p: u32) -> Option<u32> {
        let proto = frame.func.proto.get();
        let reg = proto.reg.as_ref()?;
        let mut p = p;
        // A call expanded inside a copy has its position in that copy: each
        // enclosing copy is left in turn, innermost first.
        while p != crate::reg::NO_POS && p & crate::reg::INLINE_POS != 0 {
            let &(site, cpos) = reg.inline_pos.get((p & !crate::reg::INLINE_POS) as usize)?;
            let s = reg.inlines.get(site as usize)?;
            // A handler the copy pushed catches it: the call goes on.
            if let (Completion::Throw(_), Some(c)) =
                (comp, frame.handlers.last().and_then(|h| h.catch_ip))
            {
                if inline_pos_within(reg, reg.pos.get(c as usize).copied(), site) {
                    return Some(p);
                }
            }
            self.call_depth -= 1;
            if let (Completion::Throw(e), Some(callee)) = (comp, s.proto.get()) {
                let at = (cpos != crate::reg::NO_POS).then_some(cpos);
                self.record_unwind_frame(e, callee, at);
            }
            p = s.call_pos;
        }
        Some(p)
    }

    /// The frame an [`crate::reg::ROp::InlineExit`] of the copy expanded at
    /// `site` goes on in: a frame of the callee the guard let through, as
    /// its call would have made it, holding the copy's registers and set to
    /// run from `pc`. The caller's `ret_dst` is set to the call's.
    #[cold]
    #[inline(never)]
    fn inline_exit(
        &mut self,
        frame: &mut Frame,
        reg: &crate::reg::RegProto,
        site: u32,
        pc: u32,
    ) -> Box<Frame> {
        let x = reg.inlines[site as usize]
            .exit
            .as_deref()
            .expect("an exit's site says how to leave");
        let func_v = frame.locals[x.func as usize].clone();
        let Some(bf) = peek_plain_bytecode(&func_v) else {
            unreachable!("the guard let through a plain function")
        };
        let this = match x.this {
            Some(r) => frame.locals[r as usize].clone(),
            None => Value::Undefined,
        };
        let mut callee = self.take_frame(true);
        self.init_frame(&mut callee, bf, this, Value::Undefined);
        if callee.locals.len() < REG_WINDOW {
            callee.locals.resize(REG_WINDOW, Value::Undefined);
        }
        for (r, &src) in x.regs.iter().enumerate() {
            let i = (src & !crate::reg::TAKE) as usize;
            let v = if src & crate::reg::TAKE != 0 {
                std::mem::replace(&mut frame.locals[i], Value::Undefined)
            } else {
                frame.locals[i].clone()
            };
            Value::put(&mut callee.locals[r], v);
        }
        if let Some(args) = &x.args {
            for &a in args.iter() {
                callee.args.push(frame.locals[a as usize].clone());
            }
        }
        if x.func_obj {
            if let Value::Object(o) = func_v {
                callee.func_obj = Some(o);
            }
        }
        callee.ip = pc as usize;
        frame.ret_dst = x.dst;
        callee
    }

    /// The guard of an expanded `new` ([`crate::reg::ROp::InlineNew`]) of
    /// constructor `ctor` (that of [`crate::reg::ROp::InlineCall`]), and
    /// its `this`: a fresh object inheriting from `ctor`'s own `prototype`
    /// data property, as [[Construct]] makes it. `None` (the original `new`
    /// runs) when the guard fails or that is not an object.
    #[inline(never)]
    fn inline_new_this(
        &mut self,
        site: Option<&crate::reg::InlineSite>,
        ctor: &Value,
        caller: &Rc<BytecodeFunction>,
        cells: &[Rc<RefCell<Value>>],
        no_with: bool,
    ) -> Option<Value> {
        if self.call_depth >= self.max_call_depth
            || self.trace_sink.is_some()
            || !no_with
            || !inline_guard(site, ctor, caller, cells)
        {
            return None;
        }
        let Value::Object(o) = ctor else {
            return None;
        };
        let proto = match o
            .borrow()
            .own_get(&crate::value::StrKeyRef("prototype"))
            .and_then(|p| p.value().cloned())
        {
            Some(Value::Object(p)) => p,
            _ => return None,
        };
        Some(Value::Object(self.alloc_ordinary(Some(proto))))
    }

    /// `ROp::NewObjectTpl` body: build the literal from template `tpl`,
    /// MOVING its `n` values out of the registers at `at..at+n`.
    #[inline(never)]
    fn new_object_from_tpl_at(&mut self, frame: &mut Frame, at: u16, n: u16, tpl: u32) -> JsObject {
        let tpl = frame.func.proto.obj_tpls[tpl as usize].clone();
        self.new_object_from_tpl(
            &tpl,
            frame.locals[at as usize..(at + n) as usize]
                .iter_mut()
                .map(|slot| std::mem::replace(slot, Value::Undefined)),
        )
    }

    /// The register tier's rare ops. `#[inline(never)]` keeps their unioned
    /// locals out of `run_reg_frame`'s native frame (deep JS recursion must
    /// exhaust `max_call_depth` before the native stack; see `step_cold`).
    /// Cold ops never branch, return, or call JS→JS directly, so the
    /// signature carries no control flow.
    #[inline(never)]
    fn rstep_cold(
        &mut self,
        frame: &mut Frame,
        reg: &crate::reg::RegProto,
        proto: &Rc<crate::bytecode::FuncProto>,
        op: &crate::reg::ROp,
    ) -> Result<(), Value> {
        use crate::reg::ROp;
        macro_rules! rd {
            ($i:expr) => {{
                let i = $i as usize;
                if i & crate::reg::TAKE as usize != 0 {
                    std::mem::replace(
                        &mut frame.locals[i & !(crate::reg::TAKE as usize)],
                        Value::Undefined,
                    )
                } else {
                    frame.locals[i].clone()
                }
            }};
        }
        macro_rules! wr {
            ($i:expr, $v:expr) => {
                Value::put(&mut frame.locals[$i as usize], $v)
            };
        }
        match op {
            ROp::RestArgs { dst, from } => {
                let v = self.rest_args(frame, *from);
                wr!(*dst, v);
            }
            ROp::Arguments { dst } => {
                let v = self.make_arguments_object(frame);
                wr!(*dst, v);
            }
            ROp::ArgsLength { dst } => wr!(*dst, Value::Number(frame.args.len() as f64)),
            ROp::ArgsGet { dst, key } => {
                let key = rd!(*key);
                let v = self.args_get(frame, &key)?;
                wr!(*dst, v);
            }
            ROp::BindThisSloppy { reg: r } => {
                let t = std::mem::replace(&mut frame.locals[*r as usize], Value::Undefined);
                let bound = self.bind_this_sloppy(t)?;
                wr!(*r, bound);
            }
            ROp::StoreCellChecked { cell, src } => {
                let v = rd!(*src);
                let mut slot = frame.cells[*cell as usize].borrow_mut();
                if matches!(*slot, Value::Uninitialized) {
                    drop(slot);
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                *slot = v;
            }
            ROp::InitCell { cell, src } => {
                let v = rd!(*src);
                // A module's top-level cells are STABLE: mutate in place so a
                // pre-wired import binding keeps pointing at the live cell.
                if proto.stable_flags[*cell as usize] {
                    Value::put(&mut frame.cells[*cell as usize].borrow_mut(), v);
                } else {
                    let fresh = self.take_cell(v);
                    let old = std::mem::replace(&mut frame.cells[*cell as usize], fresh);
                    self.recycle_cell(old);
                }
            }
            ROp::InitCellTdz { cell } => {
                if proto.stable_flags[*cell as usize] {
                    Value::put(
                        &mut frame.cells[*cell as usize].borrow_mut(),
                        Value::Uninitialized,
                    );
                } else {
                    let fresh = self.take_cell(Value::Uninitialized);
                    let old = std::mem::replace(&mut frame.cells[*cell as usize], fresh);
                    self.recycle_cell(old);
                }
            }
            ROp::IncCell { cell, dec } => {
                let v = frame.cells[*cell as usize].borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let n = self.to_numeric(&v)?;
                let r = self.unary_arith(n, if *dec { UnaryKind::Dec } else { UnaryKind::Inc })?;
                Value::put(&mut frame.cells[*cell as usize].borrow_mut(), r);
            }
            ROp::LoadCellInit { src, dest } => {
                let v = frame.cells[*src as usize].borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                if proto.stable_flags[*dest as usize] {
                    Value::put(&mut frame.cells[*dest as usize].borrow_mut(), v);
                } else {
                    let fresh = self.take_cell(v);
                    let old = std::mem::replace(&mut frame.cells[*dest as usize], fresh);
                    self.recycle_cell(old);
                }
            }
            ROp::StoreGlobal { name, src } => {
                let v = rd!(*src);
                let name = Self::const_name_proto(proto, *name);
                self.store_global(name, v, proto.is_strict)?;
            }
            ROp::LoadGlobalTypeof { dst, name } => {
                let name = Self::const_name_proto(proto, *name);
                let g = self.realm.global;
                let v = self.get_prop(&Value::Object(g), &PropertyKey::Str(name))?;
                wr!(*dst, v);
            }
            ROp::DeclareGlobal { name, deletable } => {
                let name = Self::const_name_proto(proto, *name);
                self.declare_global(name, *deletable)?;
            }
            ROp::CanDeclareGlobalFunc { name } => {
                let name = Self::const_name_proto(proto, *name);
                self.can_declare_global_func(name)?;
            }
            ROp::DefineGlobalFunc {
                name,
                deletable,
                src,
            } => {
                // Clone, not move: `src` may be a live register (the
                // translator does not canonicalize this operand).
                let v = rd!(*src);
                let name = Self::const_name_proto(proto, *name);
                self.define_global_func(name, v, *deletable);
            }
            ROp::InstanceOf { dst, a, b } => {
                let (a, b) = (rd!(*a), rd!(*b));
                let r = self.instance_of(&a, &b)?;
                wr!(*dst, Value::Bool(r));
            }
            ROp::DelProp { dst, obj, name } => {
                let obj = rd!(*obj);
                let name = Self::const_name_proto(proto, *name);
                let v = self.del_prop_named(obj, name, proto.is_strict)?;
                wr!(*dst, v);
            }
            ROp::DelElem { dst, obj, key } => {
                let (obj, key) = (rd!(*obj), rd!(*key));
                let v = self.del_prop_dynamic(obj, key, proto.is_strict)?;
                wr!(*dst, v);
            }
            ROp::HasProp { dst, key, obj } => {
                let (key_v, obj) = (rd!(*key), rd!(*obj));
                let key = self.to_property_key(&key_v)?;
                let r = self.has_prop(&obj, &key)?;
                wr!(*dst, Value::Bool(r));
            }
            ROp::CallSpread {
                dst,
                func,
                this,
                args,
            } => {
                let (func, this, args_arr) = (rd!(*func), rd!(*this), rd!(*args));
                let args = self.iterate_to_vec(&args_arr)?;
                let r = self.call(func, this, &args)?;
                wr!(*dst, r);
            }
            ROp::NewSpread { dst, ctor, args } => {
                let (ctor, args_arr) = (rd!(*ctor), rd!(*args));
                let args = self.iterate_to_vec(&args_arr)?;
                let r = self.construct(&ctor, &args, &ctor)?;
                wr!(*dst, r);
            }
            ROp::ThrowConstAssign => {
                return Err(self.throw_type("Assignment to constant variable."));
            }
            ROp::NewObject { dst } => wr!(*dst, Value::Object(self.new_object())),
            ROp::NewArray { dst, at, n } => {
                let mut elems = Vec::with_capacity(*n as usize);
                for i in *at..*at + *n {
                    elems.push(std::mem::replace(
                        &mut frame.locals[i as usize],
                        Value::Undefined,
                    ));
                }
                wr!(*dst, Value::Object(self.new_array(elems)));
            }
            ROp::ArraySpread { arr, src } => {
                let (arr_v, src) = (rd!(*arr), rd!(*src));
                self.array_spread(&arr_v, &src)?;
            }
            ROp::DefineProp {
                kind,
                obj,
                key,
                val,
            } => {
                let (obj, key_v, value) = (rd!(*obj), rd!(*key), rd!(*val));
                self.define_prop_kind(*kind, &obj, &key_v, value)?;
            }
            ROp::SetHomeObject { obj, val } => {
                let (home, m) = (rd!(*obj), rd!(*val));
                Self::set_home_object_op(&home, &m);
            }
            ROp::ObjectSpread { target, src } => {
                let (target, src) = (rd!(*target), rd!(*src));
                self.object_spread(&target, &src)?;
            }
            ROp::CopyDataPropsExcept { target, src, at, n } => {
                let mut excluded: Vec<PropertyKey> = Vec::with_capacity(*n as usize);
                for i in *at..*at + *n {
                    let k = std::mem::replace(&mut frame.locals[i as usize], Value::Undefined);
                    excluded.push(self.to_property_key(&k)?);
                }
                let (target, src) = (rd!(*target), rd!(*src));
                self.copy_data_props_except(&target, &src, &excluded)?;
            }
            ROp::GetTemplateObject { dst, idx } => {
                let v = self.template_object(frame, *idx)?;
                wr!(*dst, v);
            }
            ROp::NewRegExp {
                dst,
                pattern,
                flags,
            } => {
                let p = Self::const_name_proto(proto, *pattern);
                let f = Self::const_name_proto(proto, *flags);
                let re = self.make_regexp(p.as_str(), f.as_str())?;
                wr!(*dst, re);
            }
            ROp::ConcatStrings { dst, at, n } => {
                let parts = &frame.locals[*at as usize..(*at + *n) as usize];
                let v = self.concat_strings(parts)?;
                wr!(*dst, v);
            }
            ROp::RequireObjectCoercible { src } => {
                if frame.locals[*src as usize].is_nullish() {
                    return Err(self.throw_type("Cannot destructure a null or undefined value"));
                }
            }
            ROp::RequireCoercible { src } => {
                let v = rd!(*src);
                self.require_object_coercible(&v, "read properties of")?;
            }
            ROp::RequireIterResult { src } => {
                if !matches!(frame.locals[*src as usize], Value::Object(_)) {
                    return Err(self.throw_type("Iterator result is not an object"));
                }
            }
            ROp::SetFunctionNameFromKey { prefix, key, val } => {
                let (key, value) = (rd!(*key), rd!(*val));
                let prefix = Self::const_name_proto(proto, *prefix);
                self.set_function_name_from_key(&key, &value, prefix);
            }
            ROp::SetProtoFromLiteral { obj, src } => {
                let (obj, v) = (rd!(*obj), rd!(*src));
                Self::set_proto_from_literal(&obj, v);
            }
            ROp::GetIterator { dst, src } => {
                let v = rd!(*src);
                let it = self.get_iterator(&v)?;
                wr!(*dst, it);
            }
            ROp::IterNext { dst, it } => {
                let it = rd!(*it);
                let next = self.get_prop(&it, &crate::names::key_next())?;
                let res = self.call(next, it, &[])?;
                wr!(*dst, res);
            }
            ROp::IterStepValue { dst, next, it } => {
                let (next, it) = (rd!(*next), rd!(*it));
                let (value, done) = self.iterator_step_value(next, it)?;
                wr!(*dst, value);
                wr!(*dst + 1, Value::Bool(done));
            }
            ROp::IteratorClose { it } => {
                // Reached only on an abrupt completion (for-of / destructuring
                // landing pads), with that completion parked. Per spec
                // (IteratorClose), if the completion is a throw, any error
                // from `return()` is suppressed (the original throw wins);
                // otherwise a `return()` error propagates and a non-object
                // result is a TypeError.
                let it = rd!(*it);
                let completion_is_throw =
                    matches!(frame.finally_parks.last(), Some(Some(Completion::Throw(_))))
                        || matches!(frame.pending_completion, Some(Completion::Throw(_)));
                let ret = match self.get_prop(&it, &crate::names::key_return()) {
                    Ok(r) => r,
                    Err(e) => {
                        if completion_is_throw {
                            Value::Undefined
                        } else {
                            return Err(e);
                        }
                    }
                };
                if self.is_callable(&ret) {
                    match self.call(ret, it.clone(), &[]) {
                        Ok(v) => {
                            if !completion_is_throw && !matches!(v, Value::Object(_)) {
                                return Err(
                                    self.throw_type("iterator return() result is not an object")
                                );
                            }
                        }
                        Err(e) => {
                            if !completion_is_throw {
                                return Err(e);
                            }
                        }
                    }
                } else if !ret.is_nullish() && !completion_is_throw {
                    // GetMethod: a present but non-callable `return` is a
                    // TypeError (masked only by an in-flight throw).
                    return Err(self.throw_type("iterator return is not a function"));
                }
            }
            // Every ROp is either handled above or inline in run_reg_frame's
            // dispatch loop. Reaching here means the register-tier translator
            // emitted an op this helper doesn't know — a tier bug that must
            // stay inside the sandbox as a catchable error, not abort the host.
            _ => return Err(self.throw_internal(&format!("unhandled op in run_reg_frame: {op:?}"))),
        }
        let _ = reg;
        Ok(())
    }

    /// The register tier's call of a native function: what
    /// [`Vm::call_valuevec`] does for one (depth guard, collection blocked
    /// for the duration), with the arguments passed as the slice of the
    /// caller's registers they already occupy, `at..at + argc`, instead of
    /// being moved into a pooled buffer and dropped from there. The
    /// registers are dead operand slots and are left `undefined`, as the
    /// move left them. The caller's frame is a local of the register loop:
    /// nothing the native function runs can reach it.
    ///
    /// The depth guard's failure is a separate function, so that this one
    /// has a single result, written once where the caller reads it, and not
    /// two that meet in a temporary and are copied out after the scrub.
    #[inline(never)]
    fn call_native_at(
        &mut self,
        native: NativeFn,
        this: Value,
        regs: &mut [Value; REG_WINDOW],
        at: usize,
        argc: usize,
    ) -> Result<Value, Value> {
        // A zero-argument window's `at` may sit one past the register file.
        let args: &mut [Value] = if argc == 0 {
            &mut []
        } else {
            &mut regs[at..at + argc]
        };
        if self.call_depth >= self.max_call_depth {
            return self.native_call_too_deep(args);
        }
        self.call_depth += 1;
        self.gc_block += 1;
        let r = native(self, this, args);
        self.gc_block -= 1;
        self.call_depth -= 1;
        // A call has a few arguments at most: one at a time, without the
        // four-at-a-time walk a whole register file is scrubbed with.
        for slot in args.iter_mut() {
            if slot.may_be_counted() {
                Value::clear(slot);
            } else {
                std::mem::forget(std::mem::replace(slot, Value::Undefined));
            }
        }
        r
    }

    /// [`Vm::call_native_at`] for a builtin with a [`NativeKind`] (its
    /// closure is `native`), whose common case runs here without the
    /// closure:
    ///
    /// - `hasOwnProperty` on a plain object with a string key: one probe of
    ///   its own keys;
    /// - `call`: see [`Vm::function_call_at`].
    #[inline(never)]
    fn call_builtin_at(
        &mut self,
        native: NativeFn,
        kind: NativeKind,
        this: Value,
        regs: &mut [Value; REG_WINDOW],
        at: usize,
        argc: usize,
    ) -> Result<Value, Value> {
        // A zero-argument window's `at` may sit one past the register file.
        let args: &mut [Value] = if argc == 0 {
            &mut []
        } else {
            &mut regs[at..at + argc]
        };
        if self.call_depth >= self.max_call_depth {
            return self.native_call_too_deep(args);
        }
        // The probe calls nothing and allocates nothing the collector
        // owns: it needs neither the depth nor the collection block.
        let probe = match kind {
            NativeKind::HasOwnProperty => {
                crate::builtins::fundamental::has_own_plain(self, &this, args)
            }
            // `hasOwnProperty.call(o, k)`: the call of the target takes one
            // level more, under [`Vm::call`]'s guard.
            NativeKind::FunctionCall
                if self.call_depth + 1 < self.max_call_depth
                    && native_kind(&this) == NativeKind::HasOwnProperty =>
            {
                match args.split_first() {
                    Some((o, rest)) => crate::builtins::fundamental::has_own_plain(self, o, rest),
                    None => None,
                }
            }
            _ => None,
        };
        if let Some(b) = probe {
            scrub_args(args);
            drop(crate::value::Taken::new(this));
            return Ok(Value::Bool(b));
        }
        self.call_depth += 1;
        self.gc_block += 1;
        let r = match kind {
            NativeKind::FunctionCall => self.function_call_at(native, this, args),
            _ => native(self, this, args),
        };
        self.gc_block -= 1;
        self.call_depth -= 1;
        scrub_args(args);
        r
    }

    /// `Function.prototype.call` (the closure `native`) with `this` and
    /// `args`, entered as its own activation is. A native or bytecode
    /// target is called here with the first argument as its receiver and
    /// the rest as its arguments, read where they lie: a native one under
    /// the depth guard [`Vm::call`] applies (`hasOwnProperty`'s common case
    /// answered without its closure), a bytecode one through [`Vm::call`]
    /// itself. Any other receiver is the closure's to handle.
    #[inline]
    fn function_call_at(
        &mut self,
        native: NativeFn,
        this: Value,
        args: &[Value],
    ) -> Result<Value, Value> {
        // `Some(None)`: a bytecode target.
        let target = match &this {
            Value::Object(t) => match &t.borrow().internal {
                Internal::Function(FunctionInner::Native(nf)) => {
                    Some(Some((nf.func.clone(), nf.kind)))
                }
                Internal::Function(FunctionInner::Bytecode(_)) => Some(None),
                _ => None,
            },
            _ => None,
        };
        let Some(target) = target else {
            return native(self, this, args);
        };
        let (this_arg, rest) = match args.split_first() {
            Some((first, rest)) => (first, rest),
            None => (&Value::Undefined, &[][..]),
        };
        match target {
            // [`Vm::call`]'s guard: past the limit, it throws.
            Some((f, k)) if self.call_depth < self.max_call_depth => {
                self.call_depth += 1;
                self.gc_block += 1;
                let r = match k {
                    NativeKind::HasOwnProperty => {
                        match crate::builtins::fundamental::has_own_plain(self, this_arg, rest) {
                            Some(b) => Ok(Value::Bool(b)),
                            None => f(self, this_arg.clone(), rest),
                        }
                    }
                    _ => f(self, this_arg.clone(), rest),
                };
                self.gc_block -= 1;
                self.call_depth -= 1;
                r
            }
            _ => self.call(this, this_arg.clone(), rest),
        }
    }

    /// [`Vm::call_native_at`] at the call-depth limit: the RangeError, made
    /// at the depth the call would have run at, with the argument registers
    /// scrubbed all the same.
    #[cold]
    #[inline(never)]
    fn native_call_too_deep(&mut self, args: &mut [Value]) -> Result<Value, Value> {
        self.call_depth += 1;
        let e = self.throw_range("Maximum call stack size exceeded");
        self.call_depth -= 1;
        scrub_registers(args);
        Err(e)
    }

    /// The register tier's JS→JS fast call (`ROp::Call` with a plain sync
    /// bytecode callee): mirror of [`Vm::call_direct`] with arguments moving
    /// out of the caller's registers instead of its operand stack.
    fn call_direct_reg(
        &mut self,
        caller: &mut Box<Frame>,
        at: u16,
        argc: u16,
        bf: Rc<BytecodeFunction>,
        func_v: Value,
        this: Value,
        in_loop: bool,
    ) -> DirectCall {
        self.call_depth += 1;
        if self.call_depth > self.max_call_depth {
            self.call_depth -= 1;
            return DirectCall::Done(Err(self.throw_range("Maximum call stack size exceeded")));
        }
        // Function kernel: run frameless straight off the caller's registers
        // (the arguments sit contiguously at `at..at+argc`). A ZERO-arg
        // window's `at` may sit one past the register file — nothing was
        // ever materialized there — so slicing it would panic on the
        // out-of-range start even though the range is empty.
        if bf.proto.fn_kernel.is_some() {
            let args: &[Value] = if argc == 0 {
                &[]
            } else {
                &caller.locals[at as usize..(at + argc) as usize]
            };
            if let Some(r) = self.run_fn_kernel(&bf, args) {
                self.call_depth -= 1;
                return DirectCall::Done(r);
            }
        }
        let mut callee = self.take_frame(bf.proto.get().reg.is_some());
        let uses_arguments = bf.proto.uses_arguments;
        self.init_frame(&mut callee, bf, this, Value::Undefined);
        let direct = {
            let Frame { func, locals, .. } = &mut *callee;
            let reg = func.proto.get().reg.as_ref();
            // Under an op budget the skipped argument loads are still paid
            // for: their exact units are charged here, in one step. If the
            // budget cannot cover them the call takes the ordinary entry, so
            // the budget runs out on exactly the op it would have.
            let budget_ok = match (self.op_budget.as_mut(), reg) {
                (None, _) => true,
                (Some(budget), Some(r)) => match r.direct_args.as_deref() {
                    Some(dsts) if !uses_arguments => {
                        let units: u64 = r.costs[..dsts.len()].iter().map(|&c| u64::from(c)).sum();
                        if *budget >= units {
                            *budget -= units;
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                },
                (Some(_), None) => false,
            };
            match reg.and_then(|r| r.direct_args.as_deref()) {
                // The arguments move straight into the parameter registers
                // (see `RegProto::direct_args`); a missing one stays
                // `undefined`, a surplus one is released below.
                Some(dsts) if !uses_arguments && budget_ok => {
                    for (i, dst) in (at..at + argc).zip(dsts) {
                        let v = std::mem::replace(&mut caller.locals[i as usize], Value::Undefined);
                        Value::put(&mut locals[*dst as usize], v);
                    }
                    Some(dsts.len())
                }
                _ => None,
            }
        };
        match direct {
            Some(bound) => {
                callee.ip = bound;
                for i in (at + argc).min(at + bound as u16)..at + argc {
                    Value::put(&mut caller.locals[i as usize], Value::Undefined);
                }
            }
            None => {
                for i in at..at + argc {
                    callee.args.push(std::mem::replace(
                        &mut caller.locals[i as usize],
                        Value::Undefined,
                    ));
                }
            }
        }
        if uses_arguments {
            if let Value::Object(o) = func_v {
                callee.func_obj = Some(o);
            }
        }
        let token = self.trace_enter(&callee.func.proto);
        callee.trace_token = token;
        // `func_v` is deliberately not kept: the callee frame holds the
        // closure's code and environment itself, and the function OBJECT is
        // only needed again through `arguments.callee` (stored above).
        if in_loop && callee.func.proto.reg.is_some() {
            // The register loop runs it as its next frame and undoes the
            // depth and trace entry when it leaves.
            return DirectCall::Enter(callee);
        }
        let r = match self.run_callee_parked(caller, callee) {
            Flow::Return(v) => {
                self.trace_exit(token, false);
                Ok(v)
            }
            Flow::Throw(e) => {
                self.trace_exit(token, true);
                Err(e)
            }
            Flow::Suspend(_) => Err(self.throw_type("internal: sync function suspended")),
        };
        self.call_depth -= 1;
        DirectCall::Done(r)
    }

    /// `const_name` against a proto (the register tier has no `&Frame`
    /// borrow to spare at its call sites).
    #[inline]
    fn const_name_proto(proto: &crate::bytecode::FuncProto, idx: u32) -> JsString {
        match &proto.consts[idx as usize] {
            Const::String(s) => s.clone(),
            _ => JsString::new(""),
        }
    }

    /// One opcode. Split in two for the sake of the NATIVE stack: the hot
    /// ops (loads/stores, arithmetic, comparisons, branches, calls, property
    /// access, the fused superinstructions) are handled inline here, and every
    /// other op delegates to the `#[inline(never)]` [`Vm::step_cold`]. With
    /// one giant match, LLVM's imperfect stack coloring gave `step` a ~4 KB
    /// stack frame -- the UNION of ~190 arms' locals -- which is what a JS
    /// call's native-stack footprint is mostly made of (deep JS recursion
    /// must exhaust `max_call_depth` before the native stack). Each op has
    /// exactly ONE implementation: here, or in `step_cold`, never both.
    fn step(&mut self, frame: &mut Frame, op: &Op) -> Result<Ctl, Value> {
        macro_rules! pop {
            () => {
                frame.stack.pop().unwrap_or(Value::Undefined)
            };
        }
        macro_rules! push {
            ($v:expr) => {
                frame.stack.push($v)
            };
        }
        match op {
            Op::Nop => {}
            Op::LoadConst(i) => push!(self.const_val(frame, *i)),
            Op::LoadUndefined => push!(Value::Undefined),
            Op::LoadHole => push!(Value::Hole),
            Op::LoadNull => push!(Value::Null),
            Op::LoadTrue => push!(Value::Bool(true)),
            Op::LoadFalse => push!(Value::Bool(false)),
            Op::LoadThis => push!(frame.this.clone()),
            Op::LoadNewTarget => push!(frame.new_target.clone()),
            Op::LoadArg(i) => push!(frame
                .args
                .get(*i as usize)
                .cloned()
                .unwrap_or(Value::Undefined)),
            Op::LoadLocal(i) => {
                let v = frame.locals[*i as usize].clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                push!(v);
            }
            Op::StoreLocal(i) => {
                let v = pop!();
                frame.locals[*i as usize] = v;
            }
            Op::StoreLocalChecked(i) => {
                let v = pop!();
                let slot = &mut frame.locals[*i as usize];
                if matches!(slot, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                *slot = v;
            }
            Op::InitLocalTdz(i) => {
                frame.locals[*i as usize] = Value::Uninitialized;
            }
            // Local mirrors of the cell superinstructions — same helpers, same
            // TDZ checks, minus the Rc/RefCell indirection.
            Op::LoadLocalConst { local, konst } => {
                let v = frame.locals[*local as usize].clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                push!(v);
                push!(self.const_val(frame, *konst));
            }
            Op::CmpLocalConstBranchFalse {
                local,
                konst,
                cmp,
                target,
            } => {
                let a = frame.locals[*local as usize].clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                if !self.cmp_values(*cmp, &a, &b)? {
                    return Ok(Ctl::Jump(*target as usize));
                }
            }
            Op::CmpLocalConstBranchTrue {
                local,
                konst,
                cmp,
                target,
            } => {
                let a = frame.locals[*local as usize].clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                if self.cmp_values(*cmp, &a, &b)? {
                    return Ok(Ctl::Jump(*target as usize));
                }
            }
            Op::AddLocalConst { local, konst } => {
                let a = frame.locals[*local as usize].clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                let r = self.op_add(a, b)?;
                push!(r);
            }
            Op::ArithLocalConst { local, konst, kind } => {
                let a = frame.locals[*local as usize].clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                let r = self.arith(a, b, *kind)?;
                push!(r);
            }
            Op::IncLocalStmt { local, dec } => {
                let v = frame.locals[*local as usize].clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                // ToNumeric may run user code, but a localized binding is
                // reachable only from this frame, so read-coerce-write is
                // exactly the unfused sequence.
                let n = self.to_numeric(&v)?;
                let r = self.unary_arith(n, if *dec { UnaryKind::Dec } else { UnaryKind::Inc })?;
                frame.locals[*local as usize] = r;
            }
            Op::CopyLocal { src, dest } => {
                let v = frame.locals[*src as usize].clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                frame.locals[*dest as usize] = v;
            }
            Op::LoadCell(i) => {
                let v = frame.cells[*i as usize].borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                push!(v);
            }
            // Fused `LoadCell(cell) ; LoadConst(konst)` (see `fuse.rs`). Identical
            // to running the two ops: the cell read keeps the same TDZ check, then
            // the constant is pushed.
            Op::LoadCellConst { cell, konst } => {
                let v = frame.cells[*cell as usize].borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                push!(v);
                push!(self.const_val(frame, *konst));
            }
            Op::StoreCell(i) => {
                let v = pop!();
                *frame.cells[*i as usize].borrow_mut() = v;
            }
            Op::StoreCellChecked(i) => {
                let v = pop!();
                let mut slot = frame.cells[*i as usize].borrow_mut();
                if matches!(*slot, Value::Uninitialized) {
                    drop(slot);
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                *slot = v;
            }
            Op::InitCell(i) => {
                let v = pop!();
                // A module's top-level cells are STABLE: mutate in place so a
                // pre-wired import binding (or self-reference) keeps pointing at
                // the live cell. All other bindings get a fresh `Rc` (needed for
                // per-iteration `let` semantics).
                if frame.func.proto.stable_flags[*i as usize] {
                    *frame.cells[*i as usize].borrow_mut() = v;
                } else {
                    let fresh = self.take_cell(v);
                    let old = std::mem::replace(&mut frame.cells[*i as usize], fresh);
                    self.recycle_cell(old);
                }
            }
            Op::InitCellTdz(i) => {
                // Fresh cell holding the Temporal Dead Zone marker (a hoisted
                // `let`/`const`/`class` binding before its initializer runs).
                if frame.func.proto.stable_flags[*i as usize] {
                    *frame.cells[*i as usize].borrow_mut() = Value::Uninitialized;
                } else {
                    let fresh = self.take_cell(Value::Uninitialized);
                    let old = std::mem::replace(&mut frame.cells[*i as usize], fresh);
                    self.recycle_cell(old);
                }
            }
            Op::LoadUpvalue(i) => {
                let v = frame.func.upvalues[*i as usize].borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                push!(v);
            }
            Op::StoreUpvalue(i) => {
                let v = pop!();
                *frame.func.upvalues[*i as usize].borrow_mut() = v;
            }
            Op::StoreUpvalueChecked(i) => {
                let v = pop!();
                let mut slot = frame.func.upvalues[*i as usize].borrow_mut();
                if matches!(*slot, Value::Uninitialized) {
                    drop(slot);
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                *slot = v;
            }
            Op::LoadGlobal(i) => {
                let name = self.const_name(frame, *i);
                let ic = frame.func.proto.ic.get(frame.ip.wrapping_sub(1));
                let v = self.ic_load_global(name, ic)?;
                push!(v);
            }
            Op::StoreGlobal(i) => {
                let name = self.const_name(frame, *i);
                let v = pop!();
                let strict = frame.func.proto.is_strict;
                self.store_global(name, v, strict)?;
            }
            Op::Pop => {
                frame.stack.pop();
            }
            Op::Dup => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                push!(v);
            }
            Op::Swap => {
                let n = frame.stack.len();
                if n >= 2 {
                    frame.stack.swap(n - 1, n - 2);
                }
            }
            Op::Rot3 => {
                let n = frame.stack.len();
                if n >= 3 {
                    // a b c -> b c a
                    frame.stack[n - 3..].rotate_left(1);
                }
            }

            Op::NewObject => push!(Value::Object(self.new_object())),
            Op::NewObjectTpl { idx, n } => {
                let tpl = frame.func.proto.obj_tpls[*idx as usize].clone();
                let at = frame.stack.len() - *n as usize;
                let obj = self.new_object_from_tpl(&tpl, frame.stack.drain(at..));
                push!(Value::Object(obj));
            }
            Op::NewArray(n) => {
                let n = *n as usize;
                let at = frame.stack.len() - n;
                let elems = frame.stack.split_off(at);
                push!(Value::Object(self.new_array(elems)));
            }
            Op::GetProp(i) => {
                let name = self.const_name(frame, *i);
                let obj = pop!();
                let ic = frame.func.proto.ic.get(frame.ip.wrapping_sub(1));
                let v = self.ic_get_prop(&obj, &name, ic)?;
                push!(v);
            }
            Op::SetProp(i) => {
                let name = self.const_name(frame, *i);
                let value = pop!();
                let obj = pop!();
                let strict = frame.func.proto.is_strict;
                let ic = frame.func.proto.ic.get(frame.ip.wrapping_sub(1));
                let value = self.ic_set_prop(&obj, &name, value, strict, ic)?;
                push!(value);
            }
            Op::GetPropDynamic => {
                let key_v = pop!();
                let obj = pop!();
                let v = self.elem_get(&obj, &key_v)?;
                push!(v);
            }
            Op::SetPropDynamic => {
                let value = pop!();
                let key_v = pop!();
                let obj = pop!();
                let strict = frame.func.proto.is_strict;
                let value = self.elem_set(&obj, &key_v, value, strict)?;
                push!(value);
            }
            Op::HasProp => {
                let obj = pop!();
                let key_v = pop!();
                let key = self.to_property_key(&key_v)?;
                let r = self.has_prop(&obj, &key)?;
                push!(Value::Bool(r));
            }
            Op::JumpIfNullish(t) => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                if v.is_nullish() {
                    // An optional chain short-circuits to `undefined` even when
                    // the base was `null` (the other emit sites pop the value).
                    if let Some(top) = frame.stack.last_mut() {
                        *top = Value::Undefined;
                    }
                    return Ok(Ctl::Jump(*t as usize));
                }
            }

            Op::Call(argc) => {
                let n = *argc as usize;
                let at = frame.stack.len() - n;
                // Stack layout: [func, this, a0..]. A plain sync bytecode
                // callee takes the direct path: its args MOVE straight from
                // this operand stack into the pooled callee frame.
                if let Some(bf) = peek_plain_bytecode(&frame.stack[at - 2]) {
                    return self.call_direct(frame, at, bf, true);
                } else {
                    // Move the argument values into a pooled buffer rather than
                    // `split_off` (which allocates a fresh Vec on every call).
                    let mut args = self.take_value_vec();
                    args.extend(frame.stack.drain(at..));
                    let this = pop!();
                    let func = pop!();
                    // Owned-args path: the pooled buffer moves into the callee
                    // frame (recycled by its recycle_frame), skipping the second
                    // copy make_frame's slice path would do.
                    let r = self.call_valuevec(func, this, args);
                    push!(r?);
                }
            }
            Op::CallMethodless(argc) => {
                let n = *argc as usize;
                let at = frame.stack.len() - n;
                // Stack layout: [func, a0..] — no explicit `this`.
                if let Some(bf) = peek_plain_bytecode(&frame.stack[at - 1]) {
                    return self.call_direct(frame, at, bf, false);
                } else {
                    let mut args = self.take_value_vec();
                    args.extend(frame.stack.drain(at..));
                    let func = pop!();
                    let r = self.call_valuevec(func, Value::Undefined, args);
                    push!(r?);
                }
            }
            Op::CallSpread => {
                let args_arr = pop!();
                let this = pop!();
                let func = pop!();
                let args = self.iterate_to_vec(&args_arr)?;
                let r = self.call(func, this, &args)?;
                push!(r);
            }
            Op::New(argc) => {
                let n = *argc as usize;
                let at = frame.stack.len() - n;
                let args = frame.stack.split_off(at);
                let ctor = pop!();
                let r = self.construct(&ctor, &args, &ctor)?;
                push!(r);
            }
            Op::NewSpread => {
                let args_arr = pop!();
                let ctor = pop!();
                let args = self.iterate_to_vec(&args_arr)?;
                let r = self.construct(&ctor, &args, &ctor)?;
                push!(r);
            }
            Op::Return => {
                let v = pop!();
                // Route through any enclosing `finally` blocks before returning.
                return self.do_completion(frame, Completion::Return(v));
            }
            Op::ReturnUndefined => {
                let v = frame.completion.clone();
                return self.do_completion(frame, Completion::Return(v));
            }

            Op::Closure(i) => {
                let f = self.closure_from_const(frame, *i)?;
                push!(f);
            }

            // ---- arithmetic ----
            Op::Add => {
                let b = pop!();
                let a = pop!();
                let r = self.op_add(a, b)?;
                push!(r);
            }
            Op::Sub => bin_arith(self, frame, ArithKind::Sub)?,
            Op::Mul => bin_arith(self, frame, ArithKind::Mul)?,
            Op::Div => bin_arith(self, frame, ArithKind::Div)?,
            Op::Mod => bin_arith(self, frame, ArithKind::Mod)?,
            Op::Pow => bin_arith(self, frame, ArithKind::Pow)?,
            Op::Neg => {
                let a = pop!();
                push!(self.unary_arith(a, UnaryKind::Neg)?);
            }
            Op::Pos => {
                // ToNumber throws TypeError for BigInt (unary + is invalid on it).
                let a = pop!();
                let n = self.to_number(&a)?;
                push!(Value::Number(n));
            }
            Op::ToNumeric => {
                // ToNumeric: like ToNumber but keeps BigInt (used by ++/-- to
                // produce the coerced old value).
                let a = pop!();
                push!(self.to_numeric(&a)?);
            }
            Op::Inc => {
                let a = pop!();
                push!(self.unary_arith(a, UnaryKind::Inc)?);
            }
            Op::Dec => {
                let a = pop!();
                push!(self.unary_arith(a, UnaryKind::Dec)?);
            }
            Op::BitNot => {
                let a = pop!();
                push!(self.unary_arith(a, UnaryKind::BitNot)?);
            }
            Op::Not => {
                let a = pop!();
                push!(Value::Bool(!self.to_boolean(&a)));
            }
            Op::BitAnd => bin_arith(self, frame, ArithKind::BitAnd)?,
            Op::BitOr => bin_arith(self, frame, ArithKind::BitOr)?,
            Op::BitXor => bin_arith(self, frame, ArithKind::BitXor)?,
            Op::Shl => bin_arith(self, frame, ArithKind::Shl)?,
            Op::Shr => bin_arith(self, frame, ArithKind::Shr)?,
            Op::UShr => bin_arith(self, frame, ArithKind::UShr)?,
            Op::TypeofExpr => {
                let a = pop!();
                push!(a.typeof_value());
            }

            // ---- comparison ----
            Op::Eq => {
                let b = pop!();
                let a = pop!();
                let r = self.loose_equals(&a, &b)?;
                push!(Value::Bool(r));
            }
            Op::Ne => {
                let b = pop!();
                let a = pop!();
                let r = self.loose_equals(&a, &b)?;
                push!(Value::Bool(!r));
            }
            Op::StrictEq => {
                let b = pop!();
                let a = pop!();
                push!(Value::Bool(self.strict_equals(&a, &b)));
            }
            Op::StrictNe => {
                let b = pop!();
                let a = pop!();
                push!(Value::Bool(!self.strict_equals(&a, &b)));
            }
            Op::Lt => {
                let b = pop!();
                let a = pop!();
                let r = self.cmp_values(CmpOp::Lt, &a, &b)?;
                push!(Value::Bool(r));
            }
            Op::Gt => {
                let b = pop!();
                let a = pop!();
                let r = self.cmp_values(CmpOp::Gt, &a, &b)?;
                push!(Value::Bool(r));
            }
            Op::Le => {
                let b = pop!();
                let a = pop!();
                let r = self.cmp_values(CmpOp::Le, &a, &b)?;
                push!(Value::Bool(r));
            }
            Op::Ge => {
                let b = pop!();
                let a = pop!();
                let r = self.cmp_values(CmpOp::Ge, &a, &b)?;
                push!(Value::Bool(r));
            }
            Op::InstanceOf => {
                let ctor = pop!();
                let obj = pop!();
                let r = self.instance_of(&obj, &ctor)?;
                push!(Value::Bool(r));
            }

            // ---- control flow ----
            Op::Jump(t) => return Ok(Ctl::Jump(*t as usize)),
            Op::JumpIfTrue(t) => {
                let v = pop!();
                if self.to_boolean(&v) {
                    return Ok(Ctl::Jump(*t as usize));
                }
            }
            Op::JumpIfFalse(t) => {
                let v = pop!();
                if !self.to_boolean(&v) {
                    return Ok(Ctl::Jump(*t as usize));
                }
            }
            // Fused `cmp ; JumpIfFalse` (see `fuse.rs`). Each arm reuses the
            // SAME helper as the standalone comparison op, so coercion and any
            // thrown error are identical; the boolean the pair would materialize
            // is consumed directly by the branch instead of round-tripping the
            // operand stack. `to_boolean(Bool(r)) == r`, so the branch condition
            // matches `JumpIfFalse` exactly.
            Op::CmpBranchFalse { cmp, target } => {
                let b = pop!();
                let a = pop!();
                if !self.cmp_values(*cmp, &a, &b)? {
                    return Ok(Ctl::Jump(*target as usize));
                }
            }
            // Fused `cmp ; JumpIfTrue` — mirror of `CmpBranchFalse`; branches when
            // the comparison is true. Same helpers, so behavior is identical.
            Op::CmpBranchTrue { cmp, target } => {
                let b = pop!();
                let a = pop!();
                let r = self.cmp_values(*cmp, &a, &b)?;
                if r {
                    return Ok(Ctl::Jump(*target as usize));
                }
            }
            // Fused `LoadCellConst ; CmpBranchFalse` — a whole `i < N` loop test.
            // Same TDZ check, comparison helpers, and branch as the sequence.
            Op::CmpCellConstBranchFalse {
                cell,
                konst,
                cmp,
                target,
            } => {
                let a = frame.cells[*cell as usize].borrow().clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                if !self.cmp_values(*cmp, &a, &b)? {
                    return Ok(Ctl::Jump(*target as usize));
                }
            }
            Op::CmpCellConstBranchTrue {
                cell,
                konst,
                cmp,
                target,
            } => {
                let a = frame.cells[*cell as usize].borrow().clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                if self.cmp_values(*cmp, &a, &b)? {
                    return Ok(Ctl::Jump(*target as usize));
                }
            }
            // Fused `LoadCellConst ; Add` / `LoadCellConst ; <binop>` — the same
            // op_add / arith helpers compute the result; only the intermediate
            // stack traffic is elided.
            Op::AddCellConst { cell, konst } => {
                let a = frame.cells[*cell as usize].borrow().clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                let r = self.op_add(a, b)?;
                push!(r);
            }
            Op::ArithCellConst { cell, konst, kind } => {
                let a = frame.cells[*cell as usize].borrow().clone();
                if matches!(a, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let b = self.const_val(frame, *konst);
                let r = self.arith(a, b, *kind)?;
                push!(r);
            }
            // Fused statement-position `i++`/`--i`-style update on a cell. The
            // exact sequence semantics: TDZ-checked read, ToNumeric (which may
            // run user code that reassigns the binding — the borrow is released
            // before it runs), the same unary_arith step, plain in-place store.
            Op::IncCellStmt { cell, dec } => {
                let v = frame.cells[*cell as usize].borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                let n = self.to_numeric(&v)?;
                let r = self.unary_arith(n, if *dec { UnaryKind::Dec } else { UnaryKind::Inc })?;
                *frame.cells[*cell as usize].borrow_mut() = r;
            }
            // Fused `LoadCell(src) ; InitCell(dest)` — per-iteration `let` copy.
            Op::LoadCellInit { src, dest } => {
                let v = frame.cells[*src as usize].borrow().clone();
                if matches!(v, Value::Uninitialized) {
                    return Err(self.throw_reference("Cannot access binding before initialization"));
                }
                if frame.func.proto.stable_flags[*dest as usize] {
                    *frame.cells[*dest as usize].borrow_mut() = v;
                } else {
                    let fresh = self.take_cell(v);
                    let old = std::mem::replace(&mut frame.cells[*dest as usize], fresh);
                    self.recycle_cell(old);
                }
            }
            Op::JumpIfFalsyPeek(t) => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                if !self.to_boolean(&v) {
                    return Ok(Ctl::Jump(*t as usize));
                }
                frame.stack.pop();
            }
            Op::JumpIfTruthyPeek(t) => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                if self.to_boolean(&v) {
                    return Ok(Ctl::Jump(*t as usize));
                }
                frame.stack.pop();
            }
            Op::JumpIfNullishPeek(t) => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                if !v.is_nullish() {
                    return Ok(Ctl::Jump(*t as usize));
                }
                frame.stack.pop();
            }
            Op::JumpIfNullishDropUnder(t) => {
                // [receiver, func] with func on top: a nullish method in an
                // optional call (`o.m?.()`) short-circuits the whole chain to
                // `undefined`, unwinding the receiver too.
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                if v.is_nullish() {
                    frame.stack.pop();
                    if let Some(top) = frame.stack.last_mut() {
                        *top = Value::Undefined;
                    }
                    return Ok(Ctl::Jump(*t as usize));
                }
            }

            // ---- exceptions ----
            Op::Throw => {
                let v = pop!();
                return Err(v);
            }
            Op::PushTryHandler { catch, finally } => {
                frame.handlers.push(TryHandler {
                    catch_ip: if *catch == u32::MAX {
                        None
                    } else {
                        Some(*catch)
                    },
                    finally_ip: if *finally == u32::MAX {
                        None
                    } else {
                        Some(*finally)
                    },
                    stack_depth: frame.stack.len(),
                    with_depth: frame.with_scope.len(),
                    priv_env: frame.priv_env.clone(),
                    delegation: false,
                    delegation_return_ip: None,
                    finally_parks_depth: frame.finally_parks.len(),
                });
            }
            Op::PopTryHandler => {
                frame.handlers.pop();
            }
            Op::GetIterator => {
                let v = pop!();
                let it = self.get_iterator(&v)?;
                push!(it);
            }
            Op::IteratorNext => {
                let it = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                let next = self.get_prop(&it, &crate::names::key_next())?;
                let res = self.call(next, it, &[])?;
                push!(res);
            }
            Op::IteratorStepValue => {
                let it = pop!();
                let next = pop!();
                let (value, done) = self.iterator_step_value(next, it)?;
                push!(value);
                push!(Value::Bool(done));
            }
            Op::ForInPop => {
                if let Some((keys, ..)) = frame.enumerators.pop() {
                    self.park_forin_vec(keys);
                }
                self.forin_hint.set(None);
            }
            Op::ForInNext => {
                let (k, more) = self.for_in_next(frame);
                push!(k);
                push!(more);
            }

            // ---- generators / async ----
            Op::Await => {
                let v = pop!();
                return Ok(Ctl::Await(v));
            }
            Op::Yield => {
                let v = pop!();
                return Ok(Ctl::Yield(v));
            }
            Op::GeneratorStart => return Ok(Ctl::GeneratorStart),
            Op::YieldStar => {
                let v = pop!();
                return Ok(Ctl::YieldStar(v));
            }
            Op::ToPropertyKey => {
                let v = pop!();
                let k = self.to_property_key(&v)?;
                push!(match k {
                    PropertyKey::Str(s) => Value::String(s),
                    PropertyKey::Sym(s) => Value::Symbol(s),
                });
            }
            Op::ToStringOp => {
                let v = pop!();
                let s = self.to_js_string(&v)?;
                push!(Value::String(s));
            }
            Op::ConcatStrings(n) => {
                let n = *n as usize;
                let at = frame.stack.len() - n;
                let parts = frame.stack.split_off(at);
                let mut strs = Vec::with_capacity(parts.len());
                let mut total = 0usize;
                for p in &parts {
                    let s = self.to_js_string(p)?;
                    // Same bound as `op_add`: a template-literal join in a doubling
                    // loop (`` s = `${s}${s}` ``) must not grow without limit.
                    total += s.byte_len();
                    if total > crate::value::MAX_STRING_LEN {
                        return Err(self.throw_range("invalid string length"));
                    }
                    strs.push(s);
                }
                // Fast path when every part is well-formed (the common case):
                // a plain UTF-8 join. Otherwise go through code units so a
                // surrogate straddling a boundary re-pairs (and lone surrogates
                // survive instead of becoming U+FFFD).
                let out = if strs.iter().all(|s| s.is_well_formed()) {
                    let mut out = String::with_capacity(total);
                    for s in &strs {
                        out.push_str(s.as_str());
                    }
                    JsString::new(out)
                } else {
                    let mut units = Vec::new();
                    for s in &strs {
                        units.extend(s.code_units());
                    }
                    JsString::from_code_units(&units)
                };
                push!(Value::String(out));
            }
            Op::LoopKernel(i) => return self.run_kernel_op(frame, *i),

            _ => return self.step_cold(frame, op),
        }
        Ok(Ctl::Next)
    }

    /// The non-hot ops (declarations, names/with/eval, object/class
    /// definition, super/private, iterators' slow paths, dispose, spread,
    /// regexp, dynamic import, ...). `#[inline(never)]` keeps their (large,
    /// unioned) locals out of `step`'s frame; see `step` for why. An op
    /// handled in `step` never reaches this match.
    #[inline(never)]
    fn step_cold(&mut self, frame: &mut Frame, op: &Op) -> Result<Ctl, Value> {
        macro_rules! pop {
            () => {
                frame.stack.pop().unwrap_or(Value::Undefined)
            };
        }
        macro_rules! push {
            ($v:expr) => {
                frame.stack.push($v)
            };
        }
        match op {
            Op::RequireObjectCoercible => {
                if frame.stack.last().map(|v| v.is_nullish()).unwrap_or(true) {
                    return Err(self.throw_type("Cannot destructure a null or undefined value"));
                }
            }
            Op::BindThisSloppy => {
                let t = pop!();
                let bound = self.bind_this_sloppy(t)?;
                push!(bound);
            }
            Op::LoadRestArgs(n) => {
                let v = self.rest_args(frame, *n);
                push!(v);
            }
            Op::LoadArguments => {
                let o = self.make_arguments_object(frame);
                push!(o);
            }
            Op::ArgsLength => push!(Value::Number(frame.args.len() as f64)),
            Op::ArgsGet => {
                let key = pop!();
                let v = self.args_get(frame, &key)?;
                push!(v);
            }

            Op::LoadGlobalTypeof(i) => {
                let name = self.const_name(frame, *i);
                // `typeof` is only forgiving of an UNRESOLVABLE name; a global
                // lexical still in its TDZ throws like any other read.
                if !self.global_lexicals.is_empty() {
                    if let Some(lex) = self.global_lexicals.get(name.as_str()) {
                        let v = lex.cell.borrow().clone();
                        if matches!(v, Value::Uninitialized) {
                            return Err(self.throw_reference(&format!(
                                "Cannot access '{}' before initialization",
                                name.as_str()
                            )));
                        }
                        push!(v);
                        return Ok(Ctl::Next);
                    }
                }
                let key = PropertyKey::Str(name);
                let g = self.realm.global;
                let v = self.get_prop(&Value::Object(g), &key)?;
                push!(v);
            }
            Op::DeclareGlobal { name: i, deletable } => {
                let name = self.const_name(frame, *i);
                self.declare_global(name, *deletable)?;
            }
            Op::GlobalDeclChecks(decls) => {
                self.global_decl_checks(decls)?;
            }
            Op::DeclareGlobalLex {
                cell,
                name,
                is_const,
            } => {
                let name = self.const_name(frame, *name);
                // Fresh TDZ cell, shared: the frame slot and the realm's
                // global lexical registry hold the SAME Rc, so in-script cell
                // ops and cross-script global resolution see one binding.
                let rc = Rc::new(RefCell::new(Value::Uninitialized));
                frame.cells[*cell as usize] = rc.clone();
                self.gc_cell_roots.push(rc.clone());
                self.global_lexicals.insert(
                    name.as_str().to_string(),
                    crate::vm::GlobalLexical {
                        cell: rc,
                        is_const: *is_const,
                    },
                );
            }
            Op::GlobalRefCheckBase(i) => {
                let base = pop!();
                let resolvable = if matches!(base, Value::Object(_)) {
                    true
                } else {
                    let name = self.const_name(frame, *i);
                    self.global_lexicals.contains_key(name.as_str()) || {
                        let g = self.realm.global;
                        self.has_prop(&Value::Object(g), &PropertyKey::Str(name.clone()))?
                    }
                };
                push!(Value::Bool(resolvable));
            }
            Op::GlobalRefCheck(i) => {
                let name = self.const_name(frame, *i);
                let resolvable = self.global_lexicals.contains_key(name.as_str()) || {
                    let g = self.realm.global;
                    self.has_prop(&Value::Object(g), &PropertyKey::Str(name.clone()))?
                };
                push!(Value::Bool(resolvable));
            }
            Op::GlobalRefThrow(i) => {
                let rhs = pop!();
                let flag = pop!();
                if matches!(flag, Value::Bool(false)) {
                    let name = self.const_name(frame, *i);
                    return Err(self.throw_reference(&format!("{} is not defined", name.as_str())));
                }
                push!(rhs);
            }

            Op::CanDeclareGlobalFunc(i) => {
                let name = self.const_name(frame, *i);
                self.can_declare_global_func(name)?;
            }
            Op::DefineGlobalFunc { name: i, deletable } => {
                let name = self.const_name(frame, *i);
                let value = pop!();
                self.define_global_func(name, value, *deletable);
            }

            Op::PushWithScope => {
                let v = pop!();
                let obj = self.to_object(&v)?;
                frame.with_scope.push(obj);
            }
            Op::PopWithScope => {
                frame.with_scope.pop();
            }
            Op::LoadName { name, fallback } => {
                let nm = self.const_name(frame, *name);
                let key = PropertyKey::Str(nm);
                if let Some(obj) = self.with_lookup(frame, &key)? {
                    // Object Environment Record GetBindingValue: re-check
                    // HasProperty (the binding could have been removed by the
                    // @@unscopables getter), then read.
                    let base = Value::Object(obj);
                    if self.has_prop(&base, &key)? {
                        let v = self.get_prop(&base, &key)?;
                        push!(v);
                    } else if frame.func.proto.is_strict {
                        // Deleted since the with-lookup: strict reads throw.
                        return Err(self.throw_reference(&format!(
                            "{} is not defined",
                            key.as_str().unwrap_or("")
                        )));
                    } else {
                        push!(Value::Undefined);
                    }
                } else {
                    return self.step(frame, &(*fallback).clone());
                }
            }
            Op::StoreName { name, fallback } => {
                let nm = self.const_name(frame, *name);
                let key = PropertyKey::Str(nm);
                if let Some(obj) = self.with_lookup(frame, &key)? {
                    let v = pop!();
                    let strict = frame.func.proto.is_strict;
                    // Object Environment Record SetMutableBinding re-checks
                    // HasProperty (observably — a proxy sees `has` before
                    // `set`); a strict write to a since-deleted binding
                    // throws instead of silently re-creating it.
                    let base = Value::Object(obj);
                    let still = self.has_prop(&base, &key)?;
                    if strict && !still {
                        return Err(self.throw_reference(&format!(
                            "{} is not defined",
                            key.as_str().unwrap_or("")
                        )));
                    }
                    self.put_value(&base, &key, v, strict)?;
                } else {
                    return self.step(frame, &(*fallback).clone());
                }
            }
            Op::DeleteName(name) => {
                let nm = self.const_name(frame, *name);
                let key = PropertyKey::Str(nm);
                if let Some(obj) = self.with_lookup(frame, &key)? {
                    let r = self.delete_prop(&Value::Object(obj), &key)?;
                    push!(Value::Bool(r));
                } else {
                    // Global Environment Record DeleteBinding: a lexical
                    // binding (declarative record) is never deletable; a
                    // global-object property deletes per its configurability
                    // (NaN/undefined/var-created globals are non-configurable
                    // -> false); an unresolvable bare name reports success.
                    if key
                        .as_str()
                        .is_some_and(|s| self.global_lexicals.contains_key(s))
                    {
                        push!(Value::Bool(false));
                        return Ok(Ctl::Next);
                    }
                    let g = self.realm.global;
                    if self.has_own_or_proto(&g, &key) {
                        let r = self.delete_prop(&Value::Object(g), &key)?;
                        push!(Value::Bool(r));
                    } else {
                        push!(Value::Bool(true));
                    }
                }
            }
            Op::GetProtoOf => {
                let v = pop!();
                let proto = match &v {
                    Value::Object(o) => self.proxy_or_ordinary_get_prototype_of(o)?,
                    _ => Value::Undefined,
                };
                push!(proto);
            }
            Op::WithBaseThis => {
                // [base] -> [this]: WithBaseObject — a real with-object is the
                // call's `this`; an eval-vars scope object (a declarative
                // record in disguise) or an unresolved base is `undefined`.
                let base = pop!();
                let this = match &base {
                    Value::Object(o) => {
                        let marker = PropertyKey::Sym(self.realm.symbol_eval_vars.clone());
                        if o.borrow().own_contains_key(&marker) {
                            Value::Undefined
                        } else {
                            base.clone()
                        }
                    }
                    _ => Value::Undefined,
                };
                push!(this);
            }
            Op::ResolveNameBase(name) => {
                let nm = self.const_name(frame, *name);
                let key = PropertyKey::Str(nm);
                match self.with_lookup(frame, &key)? {
                    Some(obj) => push!(Value::Object(obj)),
                    None => push!(Value::Undefined),
                }
            }
            Op::LoadFromBase { name, fallback } => {
                let base = pop!();
                if let Value::Object(_) = &base {
                    let nm = self.const_name(frame, *name);
                    let key = PropertyKey::Str(nm);
                    // Object Environment Record GetBindingValue: re-check
                    // HasProperty (the binding may have been deleted since the
                    // base was captured), then read.
                    if self.has_prop(&base, &key)? {
                        let v = self.get_prop(&base, &key)?;
                        push!(v);
                    } else if frame.func.proto.is_strict {
                        return Err(self.throw_reference(&format!(
                            "{} is not defined",
                            key.as_str().unwrap_or("")
                        )));
                    } else {
                        push!(Value::Undefined);
                    }
                } else {
                    return self.step(frame, &(*fallback).clone());
                }
            }
            Op::StoreToBase { name, fallback } => {
                let v = pop!();
                let base = pop!();
                if let Value::Object(_) = &base {
                    let nm = self.const_name(frame, *name);
                    let key = PropertyKey::Str(nm.clone());
                    let strict = frame.func.proto.is_strict;
                    // Object Environment Record SetMutableBinding: HasProperty
                    // is re-done unconditionally (observable on a proxy env);
                    // if the binding was deleted since the base was captured, a
                    // strict write throws ReferenceError (not a silent
                    // re-create).
                    let still = self.has_prop(&base, &key)?;
                    if strict && !still {
                        return Err(
                            self.throw_reference(&format!("{} is not defined", nm.as_str()))
                        );
                    }
                    self.put_value(&base, &key, v, strict)?;
                } else {
                    frame.stack.push(v);
                    return self.step(frame, &(*fallback).clone());
                }
            }
            Op::RequireCoercible => {
                let base = pop!();
                self.require_object_coercible(&base, "read properties of")?;
            }
            Op::RequireIterResult => {
                let ok = matches!(frame.stack.last(), Some(Value::Object(_)));
                if !ok {
                    return Err(self.throw_type("Iterator result is not an object"));
                }
            }

            Op::GetTemplateObject(idx) => {
                let v = self.template_object(frame, *idx)?;
                push!(v);
            }

            Op::ArrayPushElision => {
                // For array literals we build via NewArray; elisions handled by
                // pushing undefined holes at compile time.
                push!(Value::Undefined);
            }
            Op::ArraySpread => {
                let src = pop!();
                let arr_v = pop!();
                self.array_spread(&arr_v, &src)?;
                push!(arr_v);
            }
            Op::DefineField
            | Op::DefineMethod
            | Op::DefineGetter
            | Op::DefineSetter
            | Op::DefineMethodGetter
            | Op::DefineMethodSetter => {
                let value = pop!();
                let key_v = pop!();
                let obj = pop!();
                let kind = match op {
                    Op::DefineField => crate::reg::DefKind::Field,
                    Op::DefineMethod => crate::reg::DefKind::Method,
                    Op::DefineGetter => crate::reg::DefKind::Getter,
                    Op::DefineSetter => crate::reg::DefKind::Setter,
                    Op::DefineMethodGetter => crate::reg::DefKind::MethodGetter,
                    _ => crate::reg::DefKind::MethodSetter,
                };
                self.define_prop_kind(kind, &obj, &key_v, value)?;
                push!(obj);
            }
            Op::SetHomeObject => {
                // Stack [obj, key, value] unchanged; stamp the value closure's
                // [[HomeObject]] = obj (MakeMethod) so its `super.prop` resolves.
                let n = frame.stack.len();
                if n >= 3 {
                    let home = frame.stack[n - 3].clone();
                    let m = frame.stack[n - 1].clone();
                    Self::set_home_object_op(&home, &m);
                }
            }
            Op::SetHomeObjectAt(n) => {
                let len = frame.stack.len();
                if len > *n as usize {
                    let home = frame.stack[len - 1 - *n as usize].clone();
                    if let (Value::Object(home), Value::Object(m)) =
                        (home, frame.stack[len - 1].clone())
                    {
                        if let Internal::Function(FunctionInner::Bytecode(bf)) =
                            &mut m.borrow_mut().internal
                        {
                            Rc::make_mut(bf).home_object = Some(home);
                        }
                    }
                }
            }
            Op::GetSuperBase => {
                let base = frame
                    .func
                    .home_object
                    .as_ref()
                    .and_then(|h| h.borrow().proto)
                    .map(Value::Object)
                    .unwrap_or(Value::Undefined);
                push!(base);
            }
            Op::SuperGet(k) => {
                let name = self.const_name(frame, *k);
                let base = pop!();
                let this = pop!();
                let key = PropertyKey::Str(name);
                let v = self.super_get(&base, &key, this)?;
                push!(v);
            }
            Op::SuperGetDynamic => {
                let key_v = pop!();
                let base = pop!();
                let this = pop!();
                let key = self.to_property_key(&key_v)?;
                let v = self.super_get(&base, &key, this)?;
                push!(v);
            }
            Op::SuperSet(k) => {
                let name = self.const_name(frame, *k);
                let value = pop!();
                let base = pop!();
                let this = pop!();
                let key = PropertyKey::Str(name);
                self.super_set(&base, &key, value.clone(), this, frame.func.proto.is_strict)?;
                push!(value);
            }
            Op::SuperSetDynamic => {
                let value = pop!();
                let key_v = pop!();
                let base = pop!();
                let this = pop!();
                let key = self.to_property_key(&key_v)?;
                self.super_set(&base, &key, value.clone(), this, frame.func.proto.is_strict)?;
                push!(value);
            }
            Op::ObjectSpread => {
                let src = pop!();
                let target = pop!();
                self.object_spread(&target, &src)?;
                push!(target);
            }
            Op::CopyDataPropertiesExcept(n) => {
                let at = frame.stack.len() - *n as usize;
                let raw_keys = frame.stack.split_off(at);
                let mut excluded: Vec<PropertyKey> = Vec::with_capacity(raw_keys.len());
                for k in raw_keys {
                    excluded.push(self.to_property_key(&k)?);
                }
                let src = pop!();
                let target = pop!();
                self.copy_data_props_except(&target, &src, &excluded)?;
                push!(target);
            }
            Op::PrivateGet(i) => {
                let name = self.resolve_private_name(frame, *i)?;
                let obj = pop!();
                // PrivateGet: the receiver's own [[PrivateElements]] must have
                // the name (the brand check — never the prototype chain, never
                // Proxy traps; `Object.create(instance)` is not an instance).
                let el = obj
                    .as_object()
                    .and_then(|o| o.borrow().private_get(name.id).cloned());
                let v = match el {
                    Some(PrivateElement::Field(v)) | Some(PrivateElement::Method(v)) => v,
                    Some(PrivateElement::Accessor { get: Some(g), .. }) => {
                        self.call(g, obj.clone(), &[])?
                    }
                    // An accessor with only a setter has no [[Get]].
                    Some(PrivateElement::Accessor { get: None, .. }) => {
                        return Err(self.throw_type(&format!(
                            "'{}' was defined without a getter",
                            name.description.as_str()
                        )));
                    }
                    None => {
                        return Err(self.throw_type(&format!(
                            "Cannot read private member {} from an object whose class did not declare it",
                            name.description.as_str()
                        )));
                    }
                };
                push!(v);
            }
            Op::PrivateSet(i) => {
                let name = self.resolve_private_name(frame, *i)?;
                let value = pop!();
                let obj = pop!();
                let el = obj
                    .as_object()
                    .and_then(|o| o.borrow().private_get(name.id).cloned());
                match el {
                    Some(PrivateElement::Field(_)) => {
                        if let Some(o) = obj.as_object() {
                            if let Some(t) = o.borrow_mut().privates.as_mut() {
                                t.insert(name.id, PrivateElement::Field(value.clone()));
                            }
                        }
                    }
                    // A private METHOD is never writable (spec PrivateSet step 6).
                    Some(PrivateElement::Method(_)) => {
                        return Err(self.throw_type(&format!(
                            "Cannot assign to private method {}",
                            name.description.as_str()
                        )));
                    }
                    Some(PrivateElement::Accessor { set: Some(s), .. }) => {
                        self.call(s, obj.clone(), std::slice::from_ref(&value))?;
                    }
                    Some(PrivateElement::Accessor { set: None, .. }) => {
                        return Err(self.throw_type(&format!(
                            "'{}' was defined without a setter",
                            name.description.as_str()
                        )));
                    }
                    None => {
                        return Err(self.throw_type(&format!(
                            "Cannot write private member {} to an object whose class did not declare it",
                            name.description.as_str()
                        )));
                    }
                }
                push!(value);
            }
            Op::PushPrivateEnv(keys) => {
                // NewPrivateEnvironment + AddPrivateName: mint a fresh runtime
                // name per declared key for THIS evaluation of the class.
                let mut names = Vec::with_capacity(keys.len());
                for &k in keys.iter() {
                    let key = self.const_name(frame, k);
                    // Source-visible description: strip the "@<class id>" suffix.
                    let desc = match key.as_str().rfind('@') {
                        Some(at) => JsString::new(&key.as_str()[..at]),
                        None => key.clone(),
                    };
                    let id = self.private_name_counter;
                    self.private_name_counter += 1;
                    names.push((
                        key,
                        PrivateName {
                            id,
                            description: desc,
                        },
                    ));
                }
                frame.priv_env = Some(Rc::new(PrivateEnv {
                    parent: frame.priv_env.take(),
                    names,
                }));
            }
            Op::PopPrivateEnv => {
                frame.priv_env = frame.priv_env.take().and_then(|e| e.parent.clone());
            }
            Op::PrivateFieldAdd(i) => {
                let name = self.resolve_private_name(frame, *i)?;
                let value = pop!();
                let obj = pop!();
                let Some(o) = obj.as_object() else {
                    return Err(self.throw_type("Cannot define a private field on a non-object"));
                };
                // PrivateFieldAdd / PrivateMethodOrAccessorAdd step 1: a
                // non-extensible receiver rejects new private elements.
                if !o.borrow().extensible {
                    return Err(self.throw_type(&format!(
                        "Cannot define private member {} on a non-extensible object",
                        name.description.as_str()
                    )));
                }
                if !o
                    .borrow_mut()
                    .private_add(name.id, PrivateElement::Field(value))
                {
                    return Err(self.throw_type(&format!(
                        "Cannot initialize {} twice on the same object",
                        name.description.as_str()
                    )));
                }
                push!(obj);
            }
            Op::PrivateMethodAdd(i) => {
                let name = self.resolve_private_name(frame, *i)?;
                let value = pop!();
                let obj = pop!();
                let Some(o) = obj.as_object() else {
                    return Err(self.throw_type("Cannot define a private method on a non-object"));
                };
                // PrivateFieldAdd / PrivateMethodOrAccessorAdd step 1: a
                // non-extensible receiver rejects new private elements.
                if !o.borrow().extensible {
                    return Err(self.throw_type(&format!(
                        "Cannot define private member {} on a non-extensible object",
                        name.description.as_str()
                    )));
                }
                if !o
                    .borrow_mut()
                    .private_add(name.id, PrivateElement::Method(value))
                {
                    return Err(self.throw_type(&format!(
                        "Cannot initialize {} twice on the same object",
                        name.description.as_str()
                    )));
                }
                push!(obj);
            }
            Op::PrivateAccessorAdd(i) => {
                let name = self.resolve_private_name(frame, *i)?;
                let set = pop!();
                let get = pop!();
                let obj = pop!();
                let Some(o) = obj.as_object() else {
                    return Err(self.throw_type("Cannot define a private accessor on a non-object"));
                };
                // PrivateFieldAdd / PrivateMethodOrAccessorAdd step 1: a
                // non-extensible receiver rejects new private elements.
                if !o.borrow().extensible {
                    return Err(self.throw_type(&format!(
                        "Cannot define private member {} on a non-extensible object",
                        name.description.as_str()
                    )));
                }
                let el = PrivateElement::Accessor {
                    get: (!get.is_undefined()).then_some(get),
                    set: (!set.is_undefined()).then_some(set),
                };
                if !o.borrow_mut().private_add(name.id, el) {
                    return Err(self.throw_type(&format!(
                        "Cannot initialize {} twice on the same object",
                        name.description.as_str()
                    )));
                }
                push!(obj);
            }
            Op::ConstructSuper(argc) => {
                let nt = pop!();
                let at = frame.stack.len() - *argc as usize;
                let args = frame.stack.split_off(at);
                let sup = pop!();
                let r = self.construct(&sup, &args, &nt)?;
                push!(r);
            }
            Op::ConstructSuperSpread => {
                let nt = pop!();
                let args_arr = pop!();
                let sup = pop!();
                let args = self.iterate_to_vec(&args_arr)?;
                let r = self.construct(&sup, &args, &nt)?;
                push!(r);
            }
            Op::ConstructSuperForward => {
                let nt = pop!();
                let sup = pop!();
                let args = frame.args.clone();
                let r = self.construct(&sup, &args, &nt)?;
                push!(r);
            }
            Op::BindThisCell(i) => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                let mut slot = frame.cells[*i as usize].borrow_mut();
                if !matches!(*slot, Value::Uninitialized) {
                    drop(slot);
                    return Err(self.throw_reference("Super constructor may only be called once"));
                }
                *slot = v;
            }
            Op::BindThisUpvalue(i) => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                let mut slot = frame.func.upvalues[*i as usize].borrow_mut();
                if !matches!(*slot, Value::Uninitialized) {
                    drop(slot);
                    return Err(self.throw_reference("Super constructor may only be called once"));
                }
                *slot = v;
            }
            Op::SetFunctionNameFromKey(prefix) => {
                // [.., key, fn] (peek both): SetFunctionName with the runtime
                // property key — symbols name as "[description]" (or "").
                let n = frame.stack.len();
                if n >= 2 {
                    let value = frame.stack[n - 1].clone();
                    let key = frame.stack[n - 2].clone();
                    let prefix = self.const_name(frame, *prefix);
                    self.set_function_name_from_key(&key, &value, prefix);
                }
            }
            Op::SetProtoFromLiteral => {
                let v = pop!();
                let obj = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                Self::set_proto_from_literal(&obj, v);
            }
            Op::PushDisposeScope => {
                frame.dispose_scopes.push(Vec::new());
            }
            Op::TrackDisposable { is_await } => {
                let v = frame.stack.last().cloned().unwrap_or(Value::Undefined);
                if matches!(v, Value::Null | Value::Undefined) {
                    // `await using x = null` still records an entry (method
                    // undefined) so disposal performs its Await tick; sync
                    // `using` records nothing.
                    if *is_await {
                        if let Some(scope) = frame.dispose_scopes.last_mut() {
                            scope.push((Value::Undefined, Value::Undefined));
                        }
                    }
                } else {
                    if !matches!(v, Value::Object(_)) {
                        return Err(self.throw_type(
                            "'using' declarations may only be used with object, null, or undefined values",
                        ));
                    }
                    // GetDisposeMethod: @@asyncDispose (await using, falling
                    // back to @@dispose) or @@dispose. A nullish property is
                    // "no method"; a non-callable one is a TypeError.
                    let get_method =
                        |vm: &mut Self, sym: &JsSymbol| -> Result<Option<Value>, Value> {
                            let m = vm.get_prop(&v, &PropertyKey::Sym(sym.clone()))?;
                            if m.is_nullish() {
                                return Ok(None);
                            }
                            if !vm.is_callable(&m) {
                                return Err(vm.throw_type("dispose method is not a function"));
                            }
                            Ok(Some(m))
                        };
                    let method = if *is_await {
                        let asym = self.realm.symbol_async_dispose.clone();
                        match get_method(self, &asym)? {
                            Some(m) => Some(m),
                            None => {
                                let dsym = self.realm.symbol_dispose.clone();
                                get_method(self, &dsym)?
                            }
                        }
                    } else {
                        let dsym = self.realm.symbol_dispose.clone();
                        get_method(self, &dsym)?
                    };
                    let method = method.ok_or_else(|| {
                        self.throw_type(
                            "The value being disposed does not have a [Symbol.dispose] method",
                        )
                    })?;
                    match frame.dispose_scopes.last_mut() {
                        Some(scope) => scope.push((v, method)),
                        None => {
                            return Err(self.throw_type("internal: 'using' outside a dispose scope"))
                        }
                    }
                }
            }
            Op::DisposeScope => {
                // DisposeResources: reverse order; each error converts the
                // parked completion to a throw — chaining an already-thrown
                // completion via SuppressedError(error, suppressed).
                let resources = frame.dispose_scopes.pop().unwrap_or_default();
                for (value, method) in resources.into_iter().rev() {
                    if let Err(e) = self.call(method, value, &[]) {
                        let prev = frame.finally_parks.last_mut().and_then(|s| s.take());
                        let merged = match prev {
                            Some(Completion::Throw(prev)) => self.make_suppressed_error(e, prev),
                            _ => e,
                        };
                        match frame.finally_parks.last_mut() {
                            Some(slot) => *slot = Some(Completion::Throw(merged)),
                            None => frame.pending_completion = Some(Completion::Throw(merged)),
                        }
                    }
                }
            }
            Op::DisposeAsyncNext => {
                let entry = frame.dispose_scopes.last_mut().and_then(|s| s.pop());
                match entry {
                    Some((value, method)) => {
                        let result = if matches!(method, Value::Undefined) {
                            // Nullish `await using`: nothing to call, but the
                            // landing pad still Awaits undefined.
                            Ok(Value::Undefined)
                        } else {
                            self.call(method, value, &[])
                        };
                        match result {
                            Ok(r) => {
                                push!(r);
                                push!(Value::Bool(true));
                            }
                            Err(e) => {
                                let prev = frame.finally_parks.last_mut().and_then(|s| s.take());
                                let merged = match prev {
                                    Some(Completion::Throw(prev)) => {
                                        self.make_suppressed_error(e, prev)
                                    }
                                    _ => e,
                                };
                                match frame.finally_parks.last_mut() {
                                    Some(slot) => *slot = Some(Completion::Throw(merged)),
                                    None => {
                                        frame.pending_completion = Some(Completion::Throw(merged))
                                    }
                                }
                                push!(Value::Undefined);
                                push!(Value::Bool(true));
                            }
                        }
                    }
                    None => {
                        frame.dispose_scopes.pop();
                        push!(Value::Undefined);
                        push!(Value::Bool(false));
                    }
                }
            }
            Op::MergeDisposeError => {
                let e = pop!();
                let prev = frame.finally_parks.last_mut().and_then(|s| s.take());
                let merged = match prev {
                    Some(Completion::Throw(prev)) => self.make_suppressed_error(e, prev),
                    _ => e,
                };
                match frame.finally_parks.last_mut() {
                    Some(slot) => *slot = Some(Completion::Throw(merged)),
                    None => frame.pending_completion = Some(Completion::Throw(merged)),
                }
            }
            Op::ClassLinkSuper => {
                let sup = pop!();
                let ctor = pop!();
                let ctor_obj = match &ctor {
                    Value::Object(o) => *o,
                    _ => return Err(self.throw_type("internal: class ctor not an object")),
                };
                match &sup {
                    Value::Null => {
                        // `extends null`: instances have no prototype chain; the
                        // constructor itself still inherits %Function.prototype%.
                        let p = self.get_prop(&ctor, &PropertyKey::str("prototype"))?;
                        if let Value::Object(po) = p {
                            po.borrow_mut().set_proto(None);
                        }
                    }
                    _ => {
                        if !self.is_constructor(&sup) {
                            return Err(
                                self.throw_type("Class extends value is not a constructor or null")
                            );
                        }
                        let so = match &sup {
                            Value::Object(o) => *o,
                            _ => unreachable!("constructors are objects"),
                        };
                        let sp = self.get_prop(&sup, &PropertyKey::str("prototype"))?;
                        let proto_parent =
                            match sp {
                                Value::Object(o) => Some(o),
                                Value::Null => None,
                                _ => return Err(self.throw_type(
                                    "Class extends value does not have valid prototype property",
                                )),
                            };
                        let p = self.get_prop(&ctor, &PropertyKey::str("prototype"))?;
                        if let Value::Object(po) = p {
                            po.borrow_mut().set_proto(proto_parent);
                        }
                        ctor_obj.borrow_mut().set_proto(Some(so));
                    }
                }
            }
            Op::PrivateHasOwn(i) => {
                let name = self.resolve_private_name(frame, *i)?;
                let obj = pop!();
                // `#x in v`: the RHS must be an object (spec 13.10.1 step 5).
                let Some(o) = obj.as_object() else {
                    return Err(
                        self.throw_type("Cannot use 'in' operator to search in a non-object")
                    );
                };
                let has = o.borrow().private_get(name.id).is_some();
                push!(Value::Bool(has));
            }
            Op::DeleteProp(i) => {
                let name = self.const_name(frame, *i);
                let obj = pop!();
                let strict = frame.func.proto.is_strict;
                let v = self.del_prop_named(obj, name, strict)?;
                push!(v);
            }
            Op::DeletePropDynamic => {
                let key_v = pop!();
                let obj = pop!();
                let strict = frame.func.proto.is_strict;
                let v = self.del_prop_dynamic(obj, key_v, strict)?;
                push!(v);
            }
            Op::ThrowConstAssign => {
                return Err(self.throw_type("Assignment to constant variable."));
            }
            Op::DynamicImport => {
                // Specifier already evaluated (and on the stack); coerce it to a
                // string per spec (a Symbol specifier must reject, never throw).
                // With a host hook installed, the load/link/evaluate runs as a
                // queued job (spec: HostImportModuleDynamically completes in a
                // separate job) and settles the returned promise; without one,
                // module loading is unsupported and the promise rejects.
                let spec = pop!();
                let p = self.new_promise();
                match self.to_js_string(&spec) {
                    Ok(s) => {
                        if let Some(hook) = self.dynamic_import.clone() {
                            let spec_str = s.as_str().to_string();
                            let pj = crate::gc::Rooted::new(p);
                            // The import hook is the embedder's; whatever
                            // it keeps alive it roots itself.
                            let hook = crate::gc::NoGc(hook);
                            self.microtasks.push_back(crate::vm::Microtask::job(
                                move |vm: &mut Vm| {
                                    match hook(vm, &spec_str) {
                                        Ok(ns) => vm.resolve_promise(&pj, ns),
                                        Err(e) => vm.reject_promise(&pj, e),
                                    }
                                    Ok(())
                                },
                            ));
                        } else {
                            let reason = self.make_error(
                                crate::vm::ErrorKind::Type,
                                "dynamic import is not supported",
                            );
                            self.reject_promise(&p, reason);
                        }
                    }
                    Err(e) => self.reject_promise(&p, e),
                }
                push!(Value::Object(p));
            }
            Op::MarkDelegationHandler(return_ip) => {
                if let Some(h) = frame.handlers.last_mut() {
                    h.delegation = true;
                    h.delegation_return_ip = if *return_ip == u32::MAX {
                        None
                    } else {
                        Some(*return_ip)
                    };
                }
            }
            Op::InitEvalVars => {
                // Null prototype: with-scope lookups HasProperty through the
                // chain, and Object.prototype names must not shadow globals.
                let o = self.alloc(crate::value::ObjectData::new(None, Internal::Ordinary));
                self.mark_eval_vars_scope(&o);
                // Outermost with-scope: real `with` objects entered later (and
                // the static fallback for names it doesn't hold) take priority.
                frame.with_scope.insert(0, o);
                frame.eval_vars = Some(o);
            }
            Op::DirectEvalSpread { scope } => {
                let args_arr = pop!();
                let callee = pop!();
                let args = self.iterate_to_vec(&args_arr)?;
                let is_intrinsic = match (&callee, &self.realm.eval_fn) {
                    (Value::Object(o), Some(e)) => o.same(e),
                    _ => false,
                };
                if !is_intrinsic {
                    let r = self.call(callee, Value::Undefined, &args)?;
                    push!(r);
                } else {
                    let v = self.perform_direct_eval(frame, *scope, args)?;
                    push!(v);
                }
            }
            Op::DirectEval { argc, scope } => {
                let mut args: Vec<Value> = Vec::with_capacity(*argc as usize);
                for _ in 0..*argc {
                    args.push(pop!());
                }
                args.reverse();
                let callee = pop!();
                // Direct-eval semantics apply only when the callee IS %eval%.
                let is_intrinsic = match (&callee, &self.realm.eval_fn) {
                    (Value::Object(o), Some(e)) => o.same(e),
                    _ => false,
                };
                if !is_intrinsic {
                    let r = self.call(callee, Value::Undefined, &args)?;
                    push!(r);
                } else {
                    let v = self.perform_direct_eval(frame, *scope, args)?;
                    push!(v);
                }
            }
            Op::CompletionJump { target, boundary } => {
                return self.do_completion(
                    frame,
                    Completion::Jump {
                        target: *target,
                        boundary: *boundary,
                    },
                );
            }
            Op::EnterFinally => {
                // Move the routed-in completion (if any) onto this region's
                // stack entry; the normal path parks None.
                let parked = frame.pending_completion.take();
                frame.finally_parks.push(parked);
            }
            Op::EndFinally => {
                // If a non-local completion is parked FOR THIS REGION, resume
                // it (run the next outer finally, or perform the action).
                // Otherwise the finalizer ran on the normal path: fall
                // through. Outer regions' parked completions stay parked.
                if let Some(c) = frame.finally_parks.pop().flatten() {
                    return self.do_completion(frame, c);
                }
            }

            // ---- iteration ----
            Op::IteratorClose => {
                // Reached only on an abrupt completion of a `for-of` loop, with
                // that completion parked in `pending_completion`. Per spec
                // (IteratorClose), if the completion is a throw, any error from
                // `return()` is suppressed (the original throw wins); otherwise a
                // `return()` error propagates and a non-object result is a
                // TypeError.
                let it = pop!();
                let completion_is_throw =
                    matches!(frame.finally_parks.last(), Some(Some(Completion::Throw(_))))
                        || matches!(frame.pending_completion, Some(Completion::Throw(_)));
                let ret = match self.get_prop(&it, &crate::names::key_return()) {
                    Ok(r) => r,
                    Err(e) => {
                        if completion_is_throw {
                            Value::Undefined
                        } else {
                            return Err(e);
                        }
                    }
                };
                if self.is_callable(&ret) {
                    match self.call(ret, it.clone(), &[]) {
                        Ok(v) => {
                            if !completion_is_throw && !matches!(v, Value::Object(_)) {
                                return Err(
                                    self.throw_type("iterator return() result is not an object")
                                );
                            }
                        }
                        Err(e) => {
                            if !completion_is_throw {
                                return Err(e);
                            }
                        }
                    }
                } else if !ret.is_nullish() && !completion_is_throw {
                    // GetMethod: a present but non-callable `return` is a
                    // TypeError (masked only by an in-flight throw).
                    return Err(self.throw_type("iterator return is not a function"));
                }
            }
            Op::ForInEnumerate => {
                let v = pop!();
                let idx = self.for_in_enumerate(frame, &v)?;
                push!(idx);
            }
            Op::AsyncReturn => {
                let v = pop!();
                return Ok(Ctl::Return(v));
            }

            // ---- misc ----
            Op::NewRegExp { pattern, flags } => {
                let p = self.const_name(frame, *pattern);
                let f = self.const_name(frame, *flags);
                let re = self.make_regexp(p.as_str(), f.as_str())?;
                push!(re);
            }
            Op::GetAsyncIterator => {
                let v = pop!();
                let it = self.get_async_iterator(&v)?;
                push!(it);
            }
            // Every op is either handled above or inline in the caller's
            // dispatch loop. Reaching here means the compiler emitted an op
            // this interpreter doesn't know — a tier bug that must stay
            // inside the sandbox as a catchable error, not abort the host.
            _ => return Err(self.throw_internal(&format!("unhandled op in step: {op:?}"))),
        }
        Ok(Ctl::Next)
    }

    /// Resolve `key` against the frame's active `with` scopes (innermost first).
    /// Returns the with-object that should service the binding, or `None` if no
    /// with-object provides it (so the caller falls back to lexical/global).
    ///
    /// Implements the object Environment Record `HasBinding`: a name binds to a
    /// with-object iff `HasProperty(obj, key)` is true AND it is not excluded by
    /// the object's `@@unscopables` (a name whose @@unscopables entry is truthy
    /// is treated as absent).
    /// Stamp the engine-internal marker identifying an eval-vars scope
    /// object (declarative-record emulation): `Op::WithBaseThis` yields
    /// `undefined` for it where a real with-object becomes the call's `this`.
    fn mark_eval_vars_scope(&mut self, o: &JsObject) {
        let sym = self.realm.symbol_eval_vars.clone();
        o.borrow_mut()
            .own_insert(PropertyKey::Sym(sym), Property::builtin(Value::Bool(true)));
    }

    fn with_lookup(&mut self, frame: &Frame, key: &PropertyKey) -> Result<Option<JsObject>, Value> {
        // Snapshot the scope objects so we don't borrow `frame` across the
        // `&mut self` calls below.
        let scopes: Vec<JsObject> = frame.with_scope.iter().rev().cloned().collect();
        for obj in scopes {
            let base = Value::Object(obj);
            if !self.has_prop(&base, key)? {
                continue;
            }
            // @@unscopables filter.
            let unscm = self.realm.symbol_unscopables.clone();
            let unsc = self.get_prop(&base, &PropertyKey::Sym(unscm))?;
            if let Value::Object(_) = &unsc {
                let blocked = self.get_prop(&unsc, key)?;
                if self.to_boolean(&blocked) {
                    continue;
                }
            }
            return Ok(Some(obj));
        }
        Ok(None)
    }

    fn has_own_or_proto(&self, obj: &JsObject, key: &PropertyKey) -> bool {
        let mut cur = *obj;
        loop {
            let proto = {
                let b = cur.borrow();
                if b.own_contains_key(key) {
                    return true;
                }
                b.proto
            };
            match proto {
                Some(p) => cur = p,
                None => return false,
            }
        }
    }

    /// `super.x` read: Get(base, key) with an explicit receiver. A nullish
    /// base (null home prototype) is a TypeError, like reading a property of
    /// undefined.
    fn super_get(&mut self, base: &Value, key: &PropertyKey, recv: Value) -> Result<Value, Value> {
        match base {
            Value::Object(o) => self.get_from_object(&o.clone(), key, recv),
            _ => Err(self.throw_type(&format!(
                "Cannot read properties of undefined (reading {key:?})"
            ))),
        }
    }

    /// `super.x = v`: Set(base, key, v, receiver=this); a failed write throws
    /// in strict code, like any strict PutValue.
    fn super_set(
        &mut self,
        base: &Value,
        key: &PropertyKey,
        value: Value,
        recv: Value,
        strict: bool,
    ) -> Result<(), Value> {
        match base {
            Value::Object(o) => {
                let ok = crate::builtins::reflect::reflect_set(self, &o.clone(), key, value, recv)?;
                if !ok && strict {
                    return Err(
                        self.throw_type(&format!("Cannot assign to read only property {key:?}"))
                    );
                }
                Ok(())
            }
            _ => Err(self.throw_type(&format!(
                "Cannot set properties of undefined (setting {key:?})"
            ))),
        }
    }

    /// DefinePropertyOrThrow's non-configurable guard for method/accessor
    /// definitions (`static ['prototype']() {}` must throw, not overwrite).
    fn check_redefinable(&mut self, obj: &Value, key: &PropertyKey) -> Result<(), Value> {
        if let Value::Object(o) = obj {
            let non_config = o.borrow().own_get(key).is_some_and(|p| !p.configurable);
            if non_config {
                return Err(self.throw_type(&format!("Cannot redefine property: {key:?}")));
            }
        }
        Ok(())
    }

    pub fn define_accessor(
        &self,
        obj: &Value,
        key: PropertyKey,
        get: Option<Value>,
        set: Option<Value>,
    ) {
        // Builtin prototype/constructor accessors are always non-enumerable
        // (every spec table 'get X' entry); object-literal accessors go
        // through the DefineGetter/DefineSetter ops instead.
        self.define_accessor_with(obj, key, get, set, false);
    }

    /// Install a non-enumerable `get [Symbol.species]` accessor on `ctor` that
    /// returns the receiver (`this`), the default for the species-aware builtins
    /// (`Array`, `Map`, `Set`, `Promise`, `RegExp`, `ArrayBuffer`, `%TypedArray%`).
    pub fn install_species(&mut self, ctor: &JsObject) {
        let sym = self.realm.symbol_species.clone();
        let getter = self.new_native("get [Symbol.species]", 0, |_vm, this, _a| Ok(this));
        self.define_accessor_with(
            &Value::Object(*ctor),
            PropertyKey::Sym(sym),
            Some(Value::Object(getter)),
            None,
            false,
        );
    }

    /// Define (or merge into) an accessor property, choosing its `enumerable`
    /// attribute. Object-literal accessors are enumerable; class and builtin
    /// accessors are not. Merging a get/set pair preserves the existing flag.
    pub fn define_accessor_with(
        &self,
        obj: &Value,
        key: PropertyKey,
        get: Option<Value>,
        set: Option<Value>,
        enumerable: bool,
    ) {
        let get = get.as_ref().and_then(crate::value::accessor_fn);
        let set = set.as_ref().and_then(crate::value::accessor_fn);
        if let Value::Object(o) = obj {
            let mut b = o.borrow_mut();
            match b.own_get_mut(&key) {
                Some(PropMut {
                    kind: PropertyKind::Accessor(acc),
                    ..
                }) => {
                    if get.is_some() {
                        acc.get = get;
                    }
                    if set.is_some() {
                        acc.set = set;
                    }
                }
                _ => {
                    b.own_insert(
                        key,
                        Property {
                            kind: PropertyKind::accessor(get, set),
                            writable: false,
                            enumerable,
                            configurable: true,
                        },
                    );
                }
            }
        }
    }

    pub fn make_closure(
        &self,
        proto: impl Into<crate::codecache::FuncRef>,
        upvalues: impl Into<crate::value::Upvalues>,
    ) -> JsObject {
        let upvalues = upvalues.into();
        let proto: crate::codecache::FuncRef = proto.into();
        let kind = proto.kind();
        // `num_params` already holds ExpectedArgumentCount (leading params before
        // the first default/rest), so it is the function's `length` directly.
        let length_of = |proto: &crate::codecache::FuncRef| PropertyKind::Data {
            value: Value::Number(f64::from(proto.num_params())),
        };
        // Built from the borrowed name: a short one is stored inline.
        let name_of = |proto: &crate::codecache::FuncRef| PropertyKind::Data {
            value: Value::str(proto.name()),
        };
        // An ORDINARY function's prototype object is made on first
        // observation ([`Vm::materialize_prototype`]): its slot holds
        // [`crate::value::PENDING_PROTOTYPE`] until then. Nothing
        // distinguishes an object made now from one made later — a fresh
        // ordinary object whose [[Prototype]] is this realm's
        // %Object.prototype% and whose one property is `constructor` → F —
        // so the delay is unobservable, and most closures are never
        // constructed nor have `.prototype` read.
        // A closure whose `prototype` is pending (an ordinary function) or
        // that has none (arrows, methods, async functions) starts with the
        // same slots as every other closure over its function, and shares
        // them until one is changed ([`ObjectData::new_fn_shared`]): no slot
        // buffer and no name string per closure. Generators and classes
        // have a `prototype` object of their own from the start.
        let shared_slots = match kind {
            FuncKind::Normal => Some(3u8),
            FuncKind::ClassCtor
            | FuncKind::DerivedCtor
            | FuncKind::Generator
            | FuncKind::GeneratorMethod
            | FuncKind::AsyncGenerator
            | FuncKind::AsyncGeneratorMethod => None,
            _ => Some(2u8),
        };
        if let Some(len) = shared_slots {
            proto.closure_slots(|| {
                crate::codecache::ClosureSlots::new(
                    [
                        length_of(&proto),
                        name_of(&proto),
                        PropertyKind::Data {
                            value: crate::value::PENDING_PROTOTYPE,
                        },
                    ],
                    len,
                )
            });
        }
        // Only for the buffer path below.
        let (length, name) = if shared_slots.is_none() {
            (Some(length_of(&proto)), Some(name_of(&proto)))
        } else {
            (None, None)
        };
        let bf = Rc::new(BytecodeFunction {
            proto: proto.into(),
            upvalues,
            home_object: None,
            is_class_ctor: kind.is_class_ctor(),
            captured_with: Vec::new(),
            captured_priv_env: None,
        });
        // [[Prototype]] is the function-kind intrinsic: %GeneratorFunction.prototype%,
        // %AsyncFunction.prototype%, %AsyncGeneratorFunction.prototype%, or
        // %Function.prototype% for ordinary/arrow/method functions.
        let func_proto = if matches!(
            kind,
            FuncKind::AsyncGenerator | FuncKind::AsyncGeneratorMethod
        ) {
            self.realm.async_generator_function_proto
        } else if matches!(kind, FuncKind::Generator | FuncKind::GeneratorMethod) {
            self.realm.generator_function_proto
        } else if kind.is_async() {
            self.realm.async_function_proto
        } else {
            self.realm.function_proto
        };
        // Born SHAPED under the realm's shared closure layouts: one slot
        // vector per function (and one for its `prototype` object) instead
        // of a hash table each.
        let shapes = self
            .realm
            .fn_shapes
            .get_or_init(|| crate::realm::FnShapes::new(&self.realm.shape_root));
        let hidden = |value: Value| PropertyKind::Data { value };
        let ctor_like = matches!(
            kind,
            FuncKind::Normal | FuncKind::ClassCtor | FuncKind::DerivedCtor
        );
        let generator_like = matches!(
            kind,
            FuncKind::Generator
                | FuncKind::GeneratorMethod
                | FuncKind::AsyncGenerator
                | FuncKind::AsyncGeneratorMethod
        );
        let has_prototype = ctor_like || generator_like;
        // A CLASS constructor's `prototype` is read-only (spec
        // ClassDefinitionEvaluation); other functions' are writable.
        let shape = if !has_prototype {
            &shapes.plain
        } else if kind.is_class_ctor() {
            &shapes.with_prototype_ro
        } else {
            &shapes.with_prototype
        };
        let (Some(length), Some(name)) = (length, name) else {
            return self.alloc(ObjectData::new_fn_shared(
                Some(func_proto),
                shape.clone(),
                bf,
            ));
        };
        let mut slots = crate::value::spare_slots(2 + usize::from(has_prototype));
        slots.push(length);
        slots.push(name);
        // A class constructor gets a fresh `.prototype` holding
        // `constructor` (the class definition puts the methods on it right
        // away). A generator/async-generator function's is an object whose
        // [[Prototype]] is %Generator%/%AsyncGenerator% with no
        // `constructor` (spec 27.3.3 / 27.4.3). The back-reference is
        // written once the function object exists.
        let proto_obj = if ctor_like {
            Some(self.alloc(ObjectData::new_shaped_one(
                Some(self.realm.object_proto),
                shapes.prototype_object.clone(),
                hidden(Value::Undefined),
                false,
            )))
        } else if generator_like {
            let instance_proto = if kind.is_async() {
                self.realm.async_generator_proto
            } else {
                self.realm.generator_proto
            };
            Some(self.alloc_ordinary(Some(instance_proto)))
        } else {
            None
        };
        if let Some(p) = &proto_obj {
            slots.push(hidden(Value::Object(*p)));
        }
        let mut data = ObjectData::new_shaped_with(Some(func_proto), shape.clone(), slots, false);
        data.internal = Internal::Function(FunctionInner::Bytecode(bf));
        let obj = self.alloc(data);
        if ctor_like {
            if let Some(p) = &proto_obj {
                if let Some(PropMut {
                    kind: PropertyKind::Data { value, .. },
                    ..
                }) = p.borrow_mut().own_prop_at_mut(0)
                {
                    *value = Value::Object(obj);
                }
            }
        }
        obj
    }

    /// Make the `prototype` object of `f` if it is still pending
    /// ([`crate::value::PENDING_PROTOTYPE`], see [`Vm::make_closure`]):
    /// exactly the object
    /// `make_closure` would have made eagerly — [[Prototype]]
    /// %Object.prototype%, extensible, one property `constructor` → `f`
    /// (writable, non-enumerable, configurable) — written into the slot in
    /// place, so the property's position and attributes are unchanged.
    /// A no-op for anything else. Callable at any time: the slot is written
    /// whatever its attributes (a frozen function's pending prototype is
    /// still the same unobserved object).
    pub fn materialize_prototype(&self, f: &JsObject) {
        let key = crate::value::StrKeyRef("prototype");
        {
            let b = f.borrow();
            let pending = matches!(b.internal, Internal::Function(FunctionInner::Bytecode(_)))
                && matches!(
                    b.own_get(&key),
                    Some(PropRef {
                        kind: PropertyKind::Data { value },
                        ..
                    }) if crate::value::is_pending_prototype(value)
                );
            if !pending {
                return;
            }
        }
        let shapes = self
            .realm
            .fn_shapes
            .get_or_init(|| crate::realm::FnShapes::new(&self.realm.shape_root));
        let p = self.alloc(ObjectData::new_shaped_one(
            Some(self.realm.object_proto),
            shapes.prototype_object.clone(),
            PropertyKind::Data {
                value: Value::Object(*f),
            },
            false,
        ));
        if let Some(slot) = f.borrow_mut().own_get_mut(&key) {
            *slot.kind = PropertyKind::Data {
                value: Value::Object(p),
            };
        }
    }

    // =====================================================================
    // Operators
    // =====================================================================

    pub fn op_add(&mut self, a: Value, b: Value) -> Result<Value, Value> {
        // Fast path: Number + Number. Both operands are already primitive
        // numbers, so ToPrimitive/ToNumeric are identities and the spec result
        // is simply their f64 sum — skip the coercion ceremony entirely. This
        // is by far the most common `+` in numeric code (loop counters, sums).
        if let (Value::Number(x), Value::Number(y)) = (&a, &b) {
            return Ok(Value::Number(x + y));
        }
        // Fast path: String + String. Both operands are already primitive —
        // ToPrimitive and ToString are identities — so the result is their
        // concatenation, with the same length cap and the same `concat` as
        // the generic route below; skipped are two identity-clone
        // ToPrimitive calls and two identity ToString round-trips (the glue
        // idiom `label + ":" + v` pays this twice per join).
        if let (Value::String(sa), Value::String(sb)) = (&a, &b) {
            if sa.byte_len() + sb.byte_len() > crate::value::MAX_STRING_LEN {
                return Err(self.throw_range("invalid string length"));
            }
            return Ok(Value::String(sa.concat(sb)));
        }
        // Fast path: a small plain string ⊕ a Number. Both operands are
        // already primitive (ToPrimitive is the identity) and the result is
        // the concatenation with the number's decimal form —
        // `push_number_string` produces the EXACT digits `to_js_string`
        // would. Formatting straight into the once-allocated result buffer
        // skips two intermediate allocations and copies per `+`. Restricted
        // to sub-rope-threshold flat strings so a big accumulator keeps
        // `concat`'s O(1) rope path (a number string is ≤ 24 bytes, so the
        // bound keeps the total in eager-copy territory either way).
        {
            let sn = match (&a, &b) {
                (Value::String(s), Value::Number(n)) => Some((s, *n, true)),
                (Value::Number(n), Value::String(s)) => Some((s, *n, false)),
                _ => None,
            };
            if let Some((s, n, str_first)) = sn {
                if let Some(flat) = s.flat_wf_bytes() {
                    if flat.len() + 24 < crate::value::ROPE_MIN_BYTES {
                        // `WfBuilder`: the common ≤22-byte result is assembled
                        // in place (no heap, no UTF-8 re-check); a longer one
                        // takes one buffer and one validation.
                        let mut out = crate::value::WfBuilder::new();
                        if str_first {
                            out.push(flat);
                            out.push_number(n);
                        } else {
                            out.push_number(n);
                            out.push(flat);
                        }
                        return Ok(Value::String(out.finish()));
                    }
                }
            }
        }
        let pa = self.to_primitive(&a, Hint::Default)?;
        let pb = self.to_primitive(&b, Hint::Default)?;
        if matches!(pa, Value::String(_)) || matches!(pb, Value::String(_)) {
            let sa = self.to_js_string(&pa)?;
            let sb = self.to_js_string(&pb)?;
            let total = sa.byte_len() + sb.byte_len();
            // Bound a single concatenation so a doubling loop (`s += s`) cannot
            // grow a string without limit and OOM the host. The cap is well above
            // any legitimate string; exceeding it throws RangeError, matching how
            // `repeat`/`padStart` already guard eager string growth.
            if total > crate::value::MAX_STRING_LEN {
                return Err(self.throw_range("invalid string length"));
            }
            // Code-unit-preserving concatenation (re-pairs surrogates that
            // straddle the boundary); the common all-UTF-8 case is a plain
            // `push_str` under the hood.
            Ok(Value::String(sa.concat(&sb)))
        } else {
            let xa = self.to_numeric(&pa)?;
            let xb = self.to_numeric(&pb)?;
            match (xa, xb) {
                (Value::BigInt(x), Value::BigInt(y)) => {
                    Ok(Value::bigint((*x).clone() + (*y).clone()))
                }
                (Value::Number(x), Value::Number(y)) => Ok(Value::Number(x + y)),
                _ => {
                    Err(self
                        .throw_type("Cannot mix BigInt and other types, use explicit conversions"))
                }
            }
        }
    }

    /// ToNumeric: ToPrimitive(number) then keep BigInt, else ToNumber.
    pub fn to_numeric(&mut self, v: &Value) -> Result<Value, Value> {
        let p = self.to_primitive(v, Hint::Number)?;
        if let Value::BigInt(_) = p {
            Ok(p)
        } else {
            Ok(Value::Number(self.to_number(&p)?))
        }
    }

    /// ToBigInt: ToPrimitive(number) then coerce. A Number throws a TypeError
    /// (unlike the `BigInt()` constructor, which converts integral Numbers).
    pub fn to_bigint(&mut self, v: &Value) -> Result<num_bigint::BigInt, Value> {
        let p = self.to_primitive(v, Hint::Number)?;
        match &p {
            Value::BigInt(n) => Ok((**n).clone()),
            Value::Bool(b) => Ok(num_bigint::BigInt::from(if *b { 1 } else { 0 })),
            Value::String(s) => parse_string_bigint(s.as_str())
                .ok_or_else(|| self.throw_syntax("Cannot convert string to a BigInt")),
            Value::Number(_) => Err(self.throw_type("Cannot convert a Number to a BigInt")),
            Value::Symbol(_) => Err(self.throw_type("Cannot convert a Symbol to a BigInt")),
            _ => Err(self.throw_type("Cannot convert undefined or null to a BigInt")),
        }
    }

    /// Binary numeric/bigint operation (already-popped operands).
    pub fn arith(&mut self, a: Value, b: Value, kind: ArithKind) -> Result<Value, Value> {
        // Fast path: Number op Number — already numeric primitives, so
        // ToNumeric is the identity. Covers the common arithmetic/bitwise mix
        // in hot loops without the per-operand ToPrimitive/ToNumber detour.
        if let (Value::Number(x), Value::Number(y)) = (&a, &b) {
            return Ok(number_arith(*x, *y, kind));
        }
        let xa = self.to_numeric(&a)?;
        let xb = self.to_numeric(&b)?;
        match (&xa, &xb) {
            (Value::BigInt(x), Value::BigInt(y)) => self.bigint_arith(x, y, kind),
            (Value::Number(x), Value::Number(y)) => Ok(number_arith(*x, *y, kind)),
            _ => {
                Err(self.throw_type("Cannot mix BigInt and other types, use explicit conversions"))
            }
        }
    }

    fn bigint_arith(
        &mut self,
        x: &num_bigint::BigInt,
        y: &num_bigint::BigInt,
        kind: ArithKind,
    ) -> Result<Value, Value> {
        use num_traits::{Signed, Zero};
        let x = x.clone();
        let y = y.clone();
        let v = match kind {
            ArithKind::Sub => x - y,
            ArithKind::Mul => x * y,
            ArithKind::Div => {
                if y.is_zero() {
                    return Err(self.throw_range("Division by zero"));
                }
                x / y
            }
            ArithKind::Mod => {
                if y.is_zero() {
                    return Err(self.throw_range("Division by zero"));
                }
                x % y
            }
            ArithKind::Pow => {
                if y.is_negative() {
                    return Err(self.throw_range("Exponent must be non-negative"));
                }
                match u32::try_from(y) {
                    Ok(e) if e <= 1_000_000 => num_traits::Pow::pow(x, e),
                    _ => return Err(self.throw_range("BigInt exponent too large")),
                }
            }
            ArithKind::BitAnd => x & y,
            ArithKind::BitOr => x | y,
            ArithKind::BitXor => x ^ y,
            ArithKind::Shl | ArithKind::Shr => {
                // JS BigInt: `<<` by negative shifts right and vice-versa.
                let right = matches!(kind, ArithKind::Shr);
                let neg = y.is_negative();
                let mag = y.abs();
                let amt = match u32::try_from(&mag) {
                    Ok(a) if a <= 4096 => a,
                    _ => {
                        // Huge shift: left -> 0 collapses only for right; bound it.
                        if (right ^ neg) && !x.is_zero() {
                            return Err(self.throw_range("BigInt shift too large"));
                        }
                        0
                    }
                };
                if right ^ neg {
                    x >> amt
                } else {
                    x << amt
                }
            }
            ArithKind::UShr => {
                return Err(self.throw_type("BigInts have no unsigned right shift, use >> instead"))
            }
        };
        Ok(Value::bigint(v))
    }

    /// Unary numeric/bigint operation.
    pub fn unary_arith(&mut self, a: Value, kind: UnaryKind) -> Result<Value, Value> {
        // Fast path: a Number is already numeric, so ToNumeric is the identity.
        // `++`/`--` on loop counters route through here every iteration.
        if let Value::Number(n) = a {
            return Ok(Value::Number(match kind {
                UnaryKind::Neg => -n,
                UnaryKind::Inc => n + 1.0,
                UnaryKind::Dec => n - 1.0,
                UnaryKind::BitNot => !crate::vm::to_int32(n) as f64,
            }));
        }
        let x = self.to_numeric(&a)?;
        match x {
            Value::BigInt(n) => {
                let n = (*n).clone();
                let r = match kind {
                    UnaryKind::Neg => -n,
                    UnaryKind::Inc => n + 1,
                    UnaryKind::Dec => n - 1,
                    UnaryKind::BitNot => !n,
                };
                Ok(Value::bigint(r))
            }
            Value::Number(n) => Ok(Value::Number(match kind {
                UnaryKind::Neg => -n,
                UnaryKind::Inc => n + 1.0,
                UnaryKind::Dec => n - 1.0,
                UnaryKind::BitNot => !crate::vm::to_int32(n) as f64,
            })),
            _ => Ok(Value::Number(f64::NAN)),
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn strict_equals(&self, a: &Value, b: &Value) -> bool {
        strict_equals(a, b)
    }

    pub fn loose_equals(&mut self, a: &Value, b: &Value) -> Result<bool, Value> {
        use Value::*;
        Ok(match (a, b) {
            (Undefined | Null, Undefined | Null) => true,
            (Number(x), Number(y)) => x == y,
            (String(x), String(y)) => x == y,
            (Bool(x), Bool(y)) => x == y,
            (Symbol(x), Symbol(y)) => x == y,
            (BigInt(x), BigInt(y)) => x == y,
            (Object(x), Object(y)) => x.same(y),
            (BigInt(x), Number(y)) => bigint_eq_f64(x, *y),
            (Number(x), BigInt(y)) => bigint_eq_f64(y, *x),
            (BigInt(x), String(s)) => bigint_eq_str(x, s.as_str()),
            (String(s), BigInt(y)) => bigint_eq_str(y, s.as_str()),
            (Number(_), String(_)) => {
                let nb = self.to_number(b)?;
                a.as_number().unwrap() == nb
            }
            (String(_), Number(_)) => {
                let na = self.to_number(a)?;
                na == b.as_number().unwrap()
            }
            (Bool(_), _) => {
                let na = self.to_number(a)?;
                self.loose_equals(&Number(na), b)?
            }
            (_, Bool(_)) => {
                let nb = self.to_number(b)?;
                self.loose_equals(a, &Number(nb))?
            }
            (Object(_), Number(_) | String(_) | Symbol(_) | BigInt(_)) => {
                let pa = self.to_primitive(a, Hint::Default)?;
                self.loose_equals(&pa, b)?
            }
            (Number(_) | String(_) | Symbol(_) | BigInt(_), Object(_)) => {
                let pb = self.to_primitive(b, Hint::Default)?;
                self.loose_equals(a, &pb)?
            }
            _ => false,
        })
    }

    /// Evaluate one of the eight comparison operators — the single source of
    /// truth shared by the standalone comparison ops and every fused
    /// compare-and-branch superinstruction, so coercion order and thrown
    /// errors cannot diverge between fused and unfused code.
    /// `a <cmp> consts[konst]`, identical in result and side effects to
    /// [`Vm::cmp_values`] on the materialized constant. Strict (in)equality
    /// against a string or number constant is decided against the const
    /// table directly.
    ///
    /// The answers that need nothing but a look at the operands (a number
    /// against a number constant; a string against a string constant, both
    /// stored inline, for the four equality forms, which agree on two
    /// strings) are all this function does itself, so it keeps no frame;
    /// the rest is [`Vm::cmp_const_general`].
    #[inline(never)]
    fn cmp_const(
        &mut self,
        cmp: CmpOp,
        a: &Value,
        consts: &[Const],
        konst: u32,
    ) -> Result<bool, Value> {
        // The constant's kind first, then one tag compare of the operand:
        // matching on the pair decodes the operand's tag before either.
        match &consts[konst as usize] {
            Const::String(k) if cmp.is_equality() => {
                if let Some(eq) = a.inline_string_eq(k) {
                    return Ok(eq != cmp.is_negated());
                }
            }
            Const::Number(k) => {
                if let Value::Number(x) = a {
                    return Ok(cmp_numbers(cmp, *x, *k));
                }
            }
            _ => {}
        }
        self.cmp_const_general(cmp, a, consts, konst)
    }

    /// [`Vm::cmp_const`] for every pair it does not answer itself.
    #[inline(never)]
    fn cmp_const_general(
        &mut self,
        cmp: CmpOp,
        a: &Value,
        consts: &[Const],
        konst: u32,
    ) -> Result<bool, Value> {
        if let (Value::String(x), Const::String(k)) = (a, &consts[konst as usize]) {
            if cmp.is_equality() {
                return Ok((x == k) != cmp.is_negated());
            }
        }
        let b = const_of(consts, konst);
        self.cmp_values_general(cmp, a, &b)
    }

    /// `a <cmp> null` (or `undefined`), identical to [`Vm::cmp_values`]
    /// against that value. The four equality forms only look at the tag:
    /// strictly equal is "the same one of the two", loosely equal is
    /// "either of the two" for every kind of value (`loose_equals` coerces
    /// nothing against `null`/`undefined`: its first arm or its last).
    #[inline(always)]
    fn cmp_nil(&mut self, cmp: CmpOp, a: &Value, undef: bool) -> Result<bool, Value> {
        let (nil, same) = match a {
            Value::Undefined => (true, undef),
            Value::Null => (true, !undef),
            _ => (false, false),
        };
        match cmp {
            CmpOp::StrictEq => Ok(same),
            CmpOp::StrictNe => Ok(!same),
            CmpOp::Eq => Ok(nil),
            CmpOp::Ne => Ok(!nil),
            CmpOp::Lt | CmpOp::Gt | CmpOp::Le | CmpOp::Ge => self.cmp_nil_ordered(cmp, a, undef),
        }
    }

    /// The relational forms of [`Vm::cmp_nil`], which coerce.
    #[cold]
    #[inline(never)]
    fn cmp_nil_ordered(&mut self, cmp: CmpOp, a: &Value, undef: bool) -> Result<bool, Value> {
        let b = if undef { Value::Undefined } else { Value::Null };
        self.cmp_values(cmp, a, &b)
    }

    /// Evaluate one of the eight comparison operators.
    ///
    /// The equality forms on two values of the same kind (where `==` is
    /// `===`: `loose_equals` coerces only across kinds), and the strict
    /// ones on two of different kinds, cannot throw or run user code. The
    /// usual ones are answered here, with no frame; everything else is
    /// [`Vm::cmp_values_general`].
    #[inline(never)]
    pub fn cmp_values(&mut self, cmp: CmpOp, a: &Value, b: &Value) -> Result<bool, Value> {
        if cmp.is_equality() {
            if let Some(eq) = equals_same_kind(a, b) {
                return Ok(eq != cmp.is_negated());
            }
            if cmp.is_strict() && !same_kind(a, b) {
                return Ok(cmp.is_negated());
            }
        }
        self.cmp_values_general(cmp, a, b)
    }

    /// [`Vm::cmp_values`] for every operator and pair of operands.
    #[inline(never)]
    fn cmp_values_general(&mut self, cmp: CmpOp, a: &Value, b: &Value) -> Result<bool, Value> {
        Ok(match cmp {
            CmpOp::Eq => self.loose_equals(a, b)?,
            CmpOp::Ne => !self.loose_equals(a, b)?,
            CmpOp::StrictEq => self.strict_equals(a, b),
            CmpOp::StrictNe => !self.strict_equals(a, b),
            CmpOp::Lt => self.is_less_than(a, b, true)? == Some(true),
            CmpOp::Gt => self.is_less_than(b, a, false)? == Some(true),
            CmpOp::Le => self.is_less_than(b, a, false)? == Some(false),
            CmpOp::Ge => self.is_less_than(a, b, true)? == Some(false),
        })
    }

    /// Abstract Relational Comparison `a < b` with the operands already in
    /// source order (LeftFirst = true). Returns None for unordered (NaN).
    pub fn less_than(&mut self, a: &Value, b: &Value) -> Result<Option<bool>, Value> {
        self.is_less_than(a, b, true)
    }

    /// Spec IsLessThan(x, y, LeftFirst): `left_first` selects which operand's
    /// ToPrimitive runs first, so `a > b` (which asks IsLessThan(b, a, false))
    /// still coerces `a` before `b` — coercion side effects always happen in
    /// source order.
    pub fn is_less_than(
        &mut self,
        a: &Value,
        b: &Value,
        left_first: bool,
    ) -> Result<Option<bool>, Value> {
        // Fast path: Number < Number (loop bounds, sorts). NaN is unordered, so
        // either operand being NaN yields `None` (all of `<`/`>`/`<=`/`>=`
        // become false at the call site), matching the general path below.
        if let (Value::Number(x), Value::Number(y)) = (a, b) {
            if x.is_nan() || y.is_nan() {
                return Ok(None);
            }
            return Ok(Some(x < y));
        }
        let (pa, pb) = if left_first {
            let pa = self.to_primitive(a, Hint::Number)?;
            let pb = self.to_primitive(b, Hint::Number)?;
            (pa, pb)
        } else {
            let pb = self.to_primitive(b, Hint::Number)?;
            let pa = self.to_primitive(a, Hint::Number)?;
            (pa, pb)
        };
        if let (Value::String(x), Value::String(y)) = (&pa, &pb) {
            return Ok(Some(js_string_lt(x, y)));
        }
        // BigInt comparisons (incl. BigInt vs Number / numeric String).
        match (&pa, &pb) {
            (Value::BigInt(x), Value::BigInt(y)) => return Ok(Some(x < y)),
            (Value::BigInt(x), _) => {
                if let Value::String(s) = &pb {
                    return Ok(bigint_cmp_str(x, s.as_str(), true));
                }
                let nb = self.to_number(&pb)?;
                return Ok(bigint_cmp_f64(x, nb, true));
            }
            (_, Value::BigInt(y)) => {
                if let Value::String(s) = &pa {
                    return Ok(bigint_cmp_str(y, s.as_str(), false));
                }
                let na = self.to_number(&pa)?;
                return Ok(bigint_cmp_f64(y, na, false));
            }
            _ => {}
        }
        let na = self.to_number(&pa)?;
        let nb = self.to_number(&pb)?;
        if na.is_nan() || nb.is_nan() {
            Ok(None)
        } else {
            Ok(Some(na < nb))
        }
    }

    pub fn instance_of(&mut self, obj: &Value, ctor: &Value) -> Result<bool, Value> {
        let cobj = match ctor {
            Value::Object(o) => *o,
            _ => return Err(self.throw_type("Right-hand side of 'instanceof' is not callable")),
        };
        // Symbol.hasInstance
        let has_inst = self.realm.symbol_has_instance.clone();
        let method = self.get_prop(ctor, &PropertyKey::Sym(has_inst))?;
        if self.is_callable(&method) {
            let r = self.call(method, ctor.clone(), std::slice::from_ref(obj))?;
            return Ok(self.to_boolean(&r));
        }
        if !cobj.borrow().is_callable() {
            return Err(self.throw_type("Right-hand side of 'instanceof' is not callable"));
        }
        // OrdinaryHasInstance: a primitive left operand is false BEFORE the
        // `prototype` property is read (its getter must not run).
        let mut cur = match obj {
            Value::Object(o) => *o,
            _ => return Ok(false),
        };
        let target_proto = self.get_prop(ctor, &PropertyKey::str("prototype"))?;
        let target_proto = match target_proto {
            Value::Object(o) => o,
            _ => return Err(self.throw_type("prototype is not an object")),
        };
        // OrdinaryHasInstance walks the chain via [[GetPrototypeOf]], which a
        // proxy in the chain routes through its trap (its own `proto` is None).
        loop {
            let proto = self.proxy_or_ordinary_get_prototype_of(&cur)?;
            match proto {
                Value::Object(p) => {
                    if p.same(&target_proto) {
                        return Ok(true);
                    }
                    cur = p;
                }
                _ => return Ok(false),
            }
        }
    }
}

/// Integral array-index probe without libm: `Some(i as usize)` exactly when
/// `i.fract() == 0.0 && (0.0..4294967295.0).contains(&i)` — i.e. `i` is a
/// non-negative integral f64 strictly below 2^32-1 (the array-index bound).
/// The saturating u32 cast round-trip IS the integrality+range test (`-0.0`
/// round-trips to `0` and compares equal, negatives/NaN/too-large all fail
/// the equality), so no libm `trunc` call is emitted.
#[inline]
fn dense_index(i: f64) -> Option<usize> {
    let iu = i as u32;
    if iu as f64 == i && iu != u32::MAX {
        Some(iu as usize)
    } else {
        None
    }
}

/// The kernel tier's element/length/push/pop fast paths, shared VERBATIM by
/// the interpreter's dispatch arms (`LoadElem`/`LoadElemAdd`/`LoadElemArith`,
/// `StoreElem`, `LoadLen`/`LenBrCmp`, `ArrayPush`/`ArrayPop`) and — under the
/// `jit` feature — the native tier's element helper shims (`crate::jit`), so
/// a native element access is the interpreter's own code by construction.
/// `None`/`false` = the fast path does not apply: the caller takes the op's
/// bail edge and the generic interpreter performs the exact spec semantics.
///
/// Dense element read: unshadowed dense array in bounds holding a non-hole
/// `Number`, or a valid-index non-BigInt typed-array element (a valid-index
/// [[Get]] reads element storage directly — own props and the prototype
/// chain are never consulted).
#[inline(always)]
pub(crate) fn kernel_elem_load(objs: &[JsObject], obj: usize, i: f64) -> Option<f64> {
    let iu = dense_index(i)?;
    let b = objs[obj].borrow();
    match &b.internal {
        Internal::Array(arr) if b.own_is_empty() => match arr.get(iu) {
            Some(Value::Number(n)) => Some(*n),
            _ => None,
        },
        Internal::TypedArray(t) if !t.kind.is_bigint() => {
            // ONE borrow of the backing buffer serves both the effective-
            // length bound (`ta_eff_length` re-borrowed it) and the byte
            // read — this arm is the whole inner loop of byte-codec
            // workloads, where the second `RefCell` round-trip per element
            // was ~7% of the instructions.
            let buf = t.buffer.borrow();
            match &buf.internal {
                Internal::ArrayBuffer(Some(bytes))
                    if iu < crate::typed_array::ta_eff_length_in(t, bytes.len()) =>
                {
                    let off = t.byte_offset + iu * t.kind.bytes();
                    Some(crate::typed_array::decode(bytes, off, t.kind))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Dense element write: in-place overwrite (exactly the `Op::SetPropDynamic`
/// fast-path conditions), an in-bounds HOLE fill, or an exact one-past-the-
/// end APPEND (both require extensibility and the dense bound — see the
/// interpreter arm's comment), or a valid-index non-BigInt typed-array write
/// (`encode` applies the per-kind conversion). `false` = bail.
#[inline(always)]
pub(crate) fn kernel_elem_store(objs: &[JsObject], obj: usize, i: f64, val: f64) -> bool {
    let Some(iu) = dense_index(i) else {
        return false;
    };
    let mut b = objs[obj].borrow_mut();
    let extensible = b.extensible;
    let props_empty = b.own_is_empty();
    match &mut b.internal {
        Internal::Array(arr) if props_empty => match arr.get_mut(iu) {
            Some(slot) if !matches!(slot, Value::Hole) => {
                *slot = Value::Number(val);
                true
            }
            Some(slot) => {
                // In-bounds hole: creation.
                if extensible {
                    *slot = Value::Number(val);
                    true
                } else {
                    false
                }
            }
            None => {
                // Exact append (no hole gap).
                if extensible && iu == arr.len() && iu < crate::value::MAX_DENSE_ARRAY {
                    arr.push(Value::Number(val));
                    true
                } else {
                    false
                }
            }
        },
        Internal::TypedArray(t) if !t.kind.is_bigint() => {
            // Single buffer borrow for bound + write (see `kernel_elem_load`).
            let kind = t.kind;
            let mut buf = t.buffer.borrow_mut();
            match &mut buf.internal {
                Internal::ArrayBuffer(Some(bytes))
                    if iu < crate::typed_array::ta_eff_length_in(t, bytes.len()) =>
                {
                    let off = t.byte_offset + iu * kind.bytes();
                    crate::typed_array::encode(bytes, off, kind, val);
                    true
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// `.length` fast path: dense array length (unshadowed only) or typed-array
/// effective length (any kind — the entry guard verified the canonical
/// accessor resolution for typed-array bases). `None` = bail.
#[inline(always)]
pub(crate) fn kernel_elem_len(objs: &[JsObject], obj: usize) -> Option<f64> {
    let b = objs[obj].borrow();
    match &b.internal {
        Internal::Array(arr) if b.own_is_empty() => Some(arr.len() as f64),
        Internal::TypedArray(t) => Some(crate::typed_array::ta_eff_length(t) as f64),
        _ => None,
    }
}

/// Pinned-native `Array.prototype.push` (receiver conditions re-checked per
/// push — see the `KOp::ArrayPush` docs): appends and returns the new
/// length, or `None` = bail to the generic `Call`.
#[inline]
pub(crate) fn kernel_array_push(
    objs: &[JsObject],
    obj: usize,
    array_proto: &JsObject,
    val: f64,
) -> Option<f64> {
    let mut b = objs[obj].borrow_mut();
    if b.own_is_empty() && b.extensible && b.proto.as_ref().is_some_and(|p| p.ptr_eq(array_proto)) {
        if let Internal::Array(arr) = &mut b.internal {
            if arr.len() < crate::value::MAX_DENSE_ARRAY {
                arr.push(Value::Number(val));
                return Some(arr.len() as f64);
            }
        }
    }
    None
}

/// Pinned-native `Array.prototype.pop`: removes and returns the last element
/// when it is a plain `Number` (an empty array's `undefined` result and a
/// trailing hole's prototype consult belong to the generic path). `None` =
/// bail.
#[inline]
pub(crate) fn kernel_array_pop(objs: &[JsObject], obj: usize) -> Option<f64> {
    let mut b = objs[obj].borrow_mut();
    if b.own_is_empty() && b.extensible {
        if let Internal::Array(arr) = &mut b.internal {
            if let Some(Value::Number(n)) = arr.last() {
                let n = *n;
                arr.pop();
                return Some(n);
            }
        }
    }
    None
}

/// `%` on Numbers. `inline(always)`: the integer fast path below is the
/// whole op for loop counters and hash/checksum idioms (`i % 3`,
/// `(a + x) % 65521`), and out of line it cost a call plus ~70 instructions
/// per `%` — 22% of `checksum`'s and 27% of `arith_loop`'s totals; only the
/// non-integral fallback pays the libm `fmod` call.
#[inline(always)]
fn js_mod(a: f64, b: f64) -> f64 {
    // Fast path: both operands integral and exactly representable (|x| <=
    // 2^53) and b != 0 — the loop-counter case. Integer remainder matches
    // libm fmod on integers (truncated division, sign of the dividend),
    // except that a zero result must carry the dividend's sign (-6 % 3 is
    // -0 in JS, as fmod also returns); restore that explicitly.
    //
    // Integrality via cast round-trip (no libm trunc): within ±2^53 the
    // i64 cast is exact, so equality holds iff the value is integral. NaN
    // casts to 0 and ±Infinity saturate, neither of which round-trips, so
    // every non-finite operand (and a ±0 divisor, whose integer form is 0)
    // falls through to the spec cases in `js_mod_slow`.
    const MAX_EXACT: i64 = 9_007_199_254_740_992; // 2^53
    let (ai, bi) = (a as i64, b as i64);
    if ai as f64 == a
        && bi as f64 == b
        && bi != 0
        && ai.unsigned_abs() <= MAX_EXACT as u64
        && bi.unsigned_abs() <= MAX_EXACT as u64
    {
        let r = ai % bi;
        if r == 0 {
            return if a.is_sign_negative() { -0.0 } else { 0.0 };
        }
        return r as f64;
    }
    js_mod_slow(a, b)
}

/// The spec special cases and the libm `fmod` fallback of [`js_mod`].
#[cold]
#[inline(never)]
fn js_mod_slow(a: f64, b: f64) -> f64 {
    if b == 0.0 || a.is_nan() || b.is_nan() || a.is_infinite() {
        f64::NAN
    } else if b.is_infinite() || a == 0.0 {
        a
    } else {
        a % b
    }
}

/// Binary arithmetic/bitwise operations dispatched by kind (Number or BigInt).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithKind {
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
}

#[derive(Clone, Copy)]
pub enum UnaryKind {
    Neg,
    Inc,
    Dec,
    BitNot,
}

fn bin_arith(vm: &mut Vm, frame: &mut Frame, kind: ArithKind) -> Result<(), Value> {
    let b = frame.stack.pop().unwrap_or(Value::Undefined);
    let a = frame.stack.pop().unwrap_or(Value::Undefined);
    let r = vm.arith(a, b, kind)?;
    frame.stack.push(r);
    Ok(())
}

/// Execute the pinned-callee kernel `ck` (guarded by the caller loop
/// kernel's entry: non-recursive, Number-returning, args/upvalues in the
/// window at `win`) and write its return value to `regs[dst]`. Returns
/// `false` when the cooperative interrupt fired on a callee back-edge — the
/// caller then unwinds exactly like one of its own interrupted edges.
#[inline(never)]
/// Write the STORE-class prop registers back to their entry-resolved
/// property slots — the activation-exit half of kernel prop localization
/// (the entry half loads every slot into the register file's tail). Runs on
/// every path that leaves the register world: normal exits, bails (which
/// route through an Exit), and interrupt unwinds. Load-only classes never
/// change, so their slots are left untouched.
fn writeback_kernel_props(
    k: &crate::bytecode::Kernel,
    objs: &[JsObject],
    prop_slots: &[u32],
    regs: &[f64],
) {
    if k.props_used.is_empty() {
        return;
    }
    let prop_base = k.n_regs as usize - k.props_used.len();
    for (i, p) in k.props_used.iter().enumerate() {
        if !p.store {
            continue;
        }
        let mut b = objs[p.oslot as usize].borrow_mut();
        match b.own_get_index_mut(prop_slots[i] as usize) {
            Some((
                _,
                PropMut {
                    kind: PropertyKind::Data { value, .. },
                    ..
                },
            )) => *value = Value::Number(regs[prop_base + i]),
            // The entry guard pinned this slot to a Number data property and
            // nothing in-region can restructure a property map; a mismatch is
            // a tier bug. Land the value on the right property by KEY instead
            // of aborting the process — best-effort, but never silent loss.
            _ => {
                b.own_insert(
                    PropertyKey::str(&p.key),
                    Property::data(Value::Number(regs[prop_base + i])),
                );
            }
        }
    }
}

/// Belt-and-braces alias check for a cell-writing function kernel
/// ([`crate::bytecode::Kernel::uv_writes`]): distinct upvalue indices are
/// distinct bindings by construction, but the buffered writes must never be
/// able to diverge from the generic write-through order, so a written cell
/// aliasing any other captured cell declines the call. Out of line to keep
/// `run_fn_kernel` small (write-free kernels skip it entirely).
#[inline(never)]
fn uv_write_cells_alias(k: &crate::bytecode::Kernel, bf: &BytecodeFunction) -> bool {
    k.uv_writes.iter().any(|&(_, u)| {
        let cell = &bf.upvalues[u as usize];
        k.locals.iter().any(|slot| {
            matches!(slot, crate::bytecode::KSlot::Upvalue(u2)
                if *u2 != u && Rc::ptr_eq(cell, &bf.upvalues[*u2 as usize]))
        })
    })
}

/// Flush a cell-writing kernel's written registers back to their cells, on
/// BOTH completions. On return this is the generic path's final cell state.
/// On an interrupt the registers hold every completed store (an upvalue
/// register is written only by translated stores), so the flush leaves
/// exactly the generic prefix state at that poll point — the same contract
/// as the loop kernels' local write-back on the interrupt unwind.
#[inline(never)]
fn flush_uv_writes(k: &crate::bytecode::Kernel, bf: &BytecodeFunction, regs: &[f64; KWIN]) {
    for &(r, u) in k.uv_writes.iter() {
        *bf.upvalues[u as usize].borrow_mut() = Value::Number(regs[usize::from(r) & KWIN_MASK]);
    }
}

/// Cross-window alias check for the pinned-callee path when any callee
/// writes cells: a written cell captured by ANOTHER callee window (whose
/// upvalue snapshot loads once per activation) or by the CALLER kernel's
/// own upvalue registers would go stale after the first flush, so any such
/// overlap declines the activation. Distinct bindings are distinct cells —
/// this only fires when the same closure (or a shared captured binding) is
/// pinned more than once. Out of line: write-free activations never call it.
#[inline(never)]
fn callee_cell_writes_alias(
    callee_bfs: &[(Rc<BytecodeFunction>, u32)],
    caller: &crate::bytecode::Kernel,
    caller_upvalues: &[Rc<RefCell<Value>>],
) -> bool {
    for (i, (bf, _)) in callee_bfs.iter().enumerate() {
        let ck = bf.proto.fn_kernel.as_ref().expect("guarded");
        for &(_, u) in ck.uv_writes.iter() {
            let cell = &bf.upvalues[u as usize];
            // The caller kernel's own upvalue snapshots.
            for slot in caller.locals.iter() {
                if let crate::bytecode::KSlot::Upvalue(cu) = slot {
                    if Rc::ptr_eq(cell, &caller_upvalues[*cu as usize]) {
                        return true;
                    }
                }
            }
            // Every OTHER callee window's captured cells (the same callee's
            // own aliases were declined per-callee at entry).
            for (j, (bf2, _)) in callee_bfs.iter().enumerate() {
                if i == j {
                    continue;
                }
                let ck2 = bf2.proto.fn_kernel.as_ref().expect("guarded");
                for slot in ck2.locals.iter() {
                    if let crate::bytecode::KSlot::Upvalue(u2) = slot {
                        if Rc::ptr_eq(cell, &bf2.upvalues[*u2 as usize]) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Outcome of a frameless function-kernel body ([`exec_fn_kernel_code`] /
/// [`run_callee_window`]). `BadOp` reports an op fn-mode translation promised
/// it never emits — a TIER BUG, but one the caller can survive: function
/// kernels are pure (registers only; cell flushes happen after the executor
/// returns), so a caller with a generic path re-runs there, and one without
/// throws a catchable internal error. Never a process abort.
enum FnKernelOut {
    Ret(Value),
    Interrupted,
    BadOp,
}

/// Execute a plain (non-recursive, frameless) FUNCTION kernel body over
/// `regs`, returning the call's result — `Value::Number`, or `Value::Bool`
/// for a boolean-typed `Ret`. Shared by the per-call [`Vm::run_fn_kernel`]
/// entry and the prepared-callback path ([`Vm::exec_prepared_kernel`]).
/// Returns `Interrupted` when the cooperative interrupt flag latched on a
/// back-edge poll — the caller owns the budget-zeroing unwind.
fn exec_fn_kernel_code(
    code: &[KOp],
    regs: &mut [f64; KWIN],
    interrupt: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    poll: &mut u32,
) -> FnKernelOut {
    let mut pc = 0usize;
    loop {
        macro_rules! branch {
            ($t:expr) => {{
                let t = $t as usize;
                if t <= pc {
                    *poll = poll.wrapping_add(1);
                    if *poll & 0xFF == 0 {
                        if let Some(flag) = interrupt {
                            if flag.load(std::sync::atomic::Ordering::Relaxed) {
                                return FnKernelOut::Interrupted;
                            }
                        }
                    }
                }
                pc = t;
                continue;
            }};
        }
        match code[pc] {
            KOp::Mov { dst, src } => {
                regs[dst as usize & KWIN_MASK] = regs[src as usize & KWIN_MASK]
            }
            KOp::Const { dst, k } => regs[dst as usize & KWIN_MASK] = k,
            KOp::Add { dst, a, b } => {
                regs[dst as usize & KWIN_MASK] =
                    regs[a as usize & KWIN_MASK] + regs[b as usize & KWIN_MASK]
            }
            KOp::AddK { dst, a, k } => {
                regs[dst as usize & KWIN_MASK] = regs[a as usize & KWIN_MASK] + k
            }
            KOp::Arith { kind, dst, a, b } => {
                regs[dst as usize & KWIN_MASK] = number_arith_raw(
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                    kind,
                )
            }
            KOp::ArithK { kind, dst, a, k } => {
                regs[dst as usize & KWIN_MASK] =
                    number_arith_raw(regs[a as usize & KWIN_MASK], k, kind)
            }
            KOp::Neg { dst, src } => {
                regs[dst as usize & KWIN_MASK] = -regs[src as usize & KWIN_MASK]
            }
            KOp::BitNot { dst, src } => {
                regs[dst as usize & KWIN_MASK] =
                    !crate::vm::to_int32(regs[src as usize & KWIN_MASK]) as f64
            }
            KOp::Br { target } => branch!(target),
            KOp::BrCmp {
                cmp,
                a,
                b,
                if_true,
                target,
            } => {
                if knum_cmp(
                    cmp,
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                ) == if_true
                {
                    branch!(target)
                }
            }
            KOp::BrCmpK {
                cmp,
                a,
                k,
                if_true,
                target,
            } => {
                if knum_cmp(cmp, regs[a as usize & KWIN_MASK], k) == if_true {
                    branch!(target)
                }
            }
            KOp::BrFalsy { src, target } => {
                if !knum_truthy(regs[src as usize & KWIN_MASK]) {
                    branch!(target)
                }
            }
            KOp::BrTruthy { src, target } => {
                if knum_truthy(regs[src as usize & KWIN_MASK]) {
                    branch!(target)
                }
            }
            KOp::CmpSet { cmp, dst, a, b } => {
                regs[dst as usize & KWIN_MASK] = if knum_cmp(
                    cmp,
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                ) {
                    1.0
                } else {
                    0.0
                }
            }
            KOp::BoolNot { dst, src } => {
                regs[dst as usize & KWIN_MASK] = if knum_truthy(regs[src as usize & KWIN_MASK]) {
                    0.0
                } else {
                    1.0
                }
            }
            KOp::Math1 { kind, dst, src } => {
                regs[dst as usize & KWIN_MASK] = kmath1(kind, regs[src as usize & KWIN_MASK])
            }
            KOp::Math2 { kind, dst, a, b } => {
                regs[dst as usize & KWIN_MASK] = kmath2(
                    kind,
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                )
            }
            KOp::Mov2 { d1, s1, d2, s2 } => {
                regs[d1 as usize & KWIN_MASK] = regs[s1 as usize & KWIN_MASK];
                regs[d2 as usize & KWIN_MASK] = regs[s2 as usize & KWIN_MASK];
                // The unfused second op remains in the next slot as a
                // branch-target landing pad; skip it.
                pc += 1;
            }
            KOp::ArithAdd {
                kind,
                dst,
                a,
                b,
                d2,
                a2,
                b2,
            } => {
                regs[dst as usize & KWIN_MASK] = number_arith_raw(
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                    kind,
                );
                regs[d2 as usize & KWIN_MASK] =
                    regs[a2 as usize & KWIN_MASK] + regs[b2 as usize & KWIN_MASK];
                pc += 1;
            }
            KOp::AddKBr { dst, a, k, target } => {
                regs[dst as usize & KWIN_MASK] = regs[a as usize & KWIN_MASK] + k;
                branch!(target)
            }
            KOp::ArithKAdd {
                kind,
                dst,
                a,
                k,
                d2,
                a2,
                b2,
            } => {
                regs[dst as usize & KWIN_MASK] =
                    number_arith_raw(regs[a as usize & KWIN_MASK], k, kind);
                regs[d2 as usize & KWIN_MASK] =
                    regs[a2 as usize & KWIN_MASK] + regs[b2 as usize & KWIN_MASK];
                pc += 1;
            }
            KOp::Ret { src, boolean } => {
                return FnKernelOut::Ret(if boolean {
                    Value::Bool(regs[src as usize & KWIN_MASK] != 0.0)
                } else {
                    Value::Number(regs[src as usize & KWIN_MASK])
                })
            }
            // A frameless kernel has no bytecode frame to bail into;
            // fn-mode translation rejects anything needing one. A
            // SelfCall implies `self_global`, dispatched by the caller.
            // Meeting one anyway is a translator bug — report it so the
            // caller can fall back or throw, instead of aborting the process.
            KOp::ArrayPush { .. }
            | KOp::ArrayPop { .. }
            | KOp::LoadElem { .. }
            | KOp::StoreElem { .. }
            | KOp::LoadLen { .. }
            | KOp::StrLen { .. }
            | KOp::CharCodeAt { .. }
            | KOp::LoadElemAdd { .. }
            | KOp::LoadElemArith { .. }
            | KOp::LenBrCmp { .. }
            | KOp::LoadProp { .. }
            | KOp::StoreProp { .. }
            | KOp::Exit { .. }
            | KOp::CallKernel { .. }
            | KOp::SelfCall { .. } => return FnKernelOut::BadOp,
        }
        pc += 1;
    }
}

/// Outcome of a pinned-callee kernel window run (see [`FnKernelOut`] for the
/// `BadOp` rationale).
enum CalleeOut {
    Ret(f64),
    Interrupted,
    BadOp,
}

/// Run a pinned-callee kernel over its own fixed window. Returns the callee's
/// `Ret` value (Number-only — the caller guard rejected boolean returns), or
/// `Interrupted` when the cooperative interrupt flag latched on a back-edge
/// poll.
fn run_callee_window(
    regs: &mut [f64; KWIN],
    ck: &crate::bytecode::Kernel,
    interrupt: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    poll: &mut u32,
) -> CalleeOut {
    let code = &ck.code;
    let mut pc = 0usize;
    loop {
        macro_rules! branch {
            ($t:expr) => {{
                let t = $t as usize;
                if t <= pc {
                    *poll = poll.wrapping_add(1);
                    if *poll & 0xFF == 0 {
                        if let Some(flag) = interrupt {
                            if flag.load(std::sync::atomic::Ordering::Relaxed) {
                                return CalleeOut::Interrupted;
                            }
                        }
                    }
                }
                pc = t;
                continue;
            }};
        }
        match code[pc] {
            KOp::Mov { dst, src } => {
                regs[dst as usize & KWIN_MASK] = regs[src as usize & KWIN_MASK]
            }
            KOp::Const { dst, k } => regs[dst as usize & KWIN_MASK] = k,
            KOp::Add { dst, a, b } => {
                regs[dst as usize & KWIN_MASK] =
                    regs[a as usize & KWIN_MASK] + regs[b as usize & KWIN_MASK]
            }
            KOp::AddK { dst, a, k } => {
                regs[dst as usize & KWIN_MASK] = regs[a as usize & KWIN_MASK] + k
            }
            KOp::Arith { kind, dst, a, b } => {
                regs[dst as usize & KWIN_MASK] = number_arith_raw(
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                    kind,
                )
            }
            KOp::ArithK { kind, dst, a, k } => {
                regs[dst as usize & KWIN_MASK] =
                    number_arith_raw(regs[a as usize & KWIN_MASK], k, kind)
            }
            KOp::Neg { dst, src } => {
                regs[dst as usize & KWIN_MASK] = -regs[src as usize & KWIN_MASK]
            }
            KOp::BitNot { dst, src } => {
                regs[dst as usize & KWIN_MASK] =
                    !crate::vm::to_int32(regs[src as usize & KWIN_MASK]) as f64
            }
            KOp::Br { target } => branch!(target),
            KOp::BrCmp {
                cmp,
                a,
                b,
                if_true,
                target,
            } => {
                if knum_cmp(
                    cmp,
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                ) == if_true
                {
                    branch!(target)
                }
            }
            KOp::BrCmpK {
                cmp,
                a,
                k,
                if_true,
                target,
            } => {
                if knum_cmp(cmp, regs[a as usize & KWIN_MASK], k) == if_true {
                    branch!(target)
                }
            }
            KOp::BrFalsy { src, target } => {
                if !knum_truthy(regs[src as usize & KWIN_MASK]) {
                    branch!(target)
                }
            }
            KOp::BrTruthy { src, target } => {
                if knum_truthy(regs[src as usize & KWIN_MASK]) {
                    branch!(target)
                }
            }
            KOp::CmpSet { cmp, dst, a, b } => {
                regs[dst as usize & KWIN_MASK] = if knum_cmp(
                    cmp,
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                ) {
                    1.0
                } else {
                    0.0
                }
            }
            KOp::BoolNot { dst, src } => {
                regs[dst as usize & KWIN_MASK] = if knum_truthy(regs[src as usize & KWIN_MASK]) {
                    0.0
                } else {
                    1.0
                }
            }
            KOp::Math1 { kind, dst, src } => {
                regs[dst as usize & KWIN_MASK] = kmath1(kind, regs[src as usize & KWIN_MASK])
            }
            KOp::Math2 { kind, dst, a, b } => {
                regs[dst as usize & KWIN_MASK] = kmath2(
                    kind,
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                )
            }
            KOp::Mov2 { d1, s1, d2, s2 } => {
                regs[d1 as usize & KWIN_MASK] = regs[s1 as usize & KWIN_MASK];
                regs[d2 as usize & KWIN_MASK] = regs[s2 as usize & KWIN_MASK];
                pc += 1;
            }
            KOp::ArithAdd {
                kind,
                dst,
                a,
                b,
                d2,
                a2,
                b2,
            } => {
                regs[dst as usize & KWIN_MASK] = number_arith_raw(
                    regs[a as usize & KWIN_MASK],
                    regs[b as usize & KWIN_MASK],
                    kind,
                );
                regs[d2 as usize & KWIN_MASK] =
                    regs[a2 as usize & KWIN_MASK] + regs[b2 as usize & KWIN_MASK];
                pc += 1;
            }
            KOp::AddKBr { dst, a, k, target } => {
                regs[dst as usize & KWIN_MASK] = regs[a as usize & KWIN_MASK] + k;
                branch!(target)
            }
            KOp::ArithKAdd {
                kind,
                dst,
                a,
                k,
                d2,
                a2,
                b2,
            } => {
                regs[dst as usize & KWIN_MASK] =
                    number_arith_raw(regs[a as usize & KWIN_MASK], k, kind);
                regs[d2 as usize & KWIN_MASK] =
                    regs[a2 as usize & KWIN_MASK] + regs[b2 as usize & KWIN_MASK];
                pc += 1;
            }
            KOp::Ret { src, boolean: _ } => {
                return CalleeOut::Ret(regs[src as usize & KWIN_MASK]);
            }
            // Impossible in a guarded callee: no bails, no exits, no
            // recursion, no nested closure calls. Meeting one is a tier bug;
            // report it (the caller throws a catchable internal error)
            // instead of aborting the process.
            KOp::ArrayPush { .. }
            | KOp::ArrayPop { .. }
            | KOp::LoadElem { .. }
            | KOp::StoreElem { .. }
            | KOp::LoadLen { .. }
            | KOp::StrLen { .. }
            | KOp::CharCodeAt { .. }
            | KOp::LoadElemAdd { .. }
            | KOp::LoadElemArith { .. }
            | KOp::LenBrCmp { .. }
            | KOp::LoadProp { .. }
            | KOp::StoreProp { .. }
            | KOp::Exit { .. }
            | KOp::SelfCall { .. }
            | KOp::CallKernel { .. } => return CalleeOut::BadOp,
        }
        pc += 1;
    }
}

/// Number (f64) arithmetic preserving the original JS semantics.
/// Numeric comparison for kernel registers — exactly the interpreter's
/// `cmp_values`/`less_than` restricted to `Number` operands: `f64` ordered
/// comparisons are false on NaN, and `==` gives NaN != NaN, +0 == -0.
#[inline]
fn knum_cmp(cmp: CmpOp, a: f64, b: f64) -> bool {
    match cmp {
        CmpOp::Eq | CmpOp::StrictEq => a == b,
        CmpOp::Ne | CmpOp::StrictNe => a != b,
        CmpOp::Lt => a < b,
        CmpOp::Gt => a > b,
        CmpOp::Le => a <= b,
        CmpOp::Ge => a >= b,
    }
}

/// ToBoolean restricted to `Number`: false for `0`, `-0`, and NaN.
#[inline]
fn knum_truthy(x: f64) -> bool {
    x != 0.0 && !x.is_nan()
}

/// Kernel Math dispatch — every arm is the SAME core its builtin uses, so a
/// kernelized `Math.round` (etc.) is bit-identical to the generic call.
fn kmath1(kind: crate::bytecode::KMath, x: f64) -> f64 {
    use crate::builtins::numbers as m;
    use crate::bytecode::KMath;
    match kind {
        KMath::Abs => x.abs(),
        KMath::Floor => x.floor(),
        KMath::Ceil => x.ceil(),
        KMath::Round => m::math_round(x),
        KMath::Trunc => x.trunc(),
        KMath::Sign => m::math_sign(x),
        KMath::Sqrt => x.sqrt(),
        KMath::Fround => m::math_fround(x),
        _ => unreachable!("binary Math kind in Math1"),
    }
}

fn kmath2(kind: crate::bytecode::KMath, a: f64, b: f64) -> f64 {
    use crate::builtins::numbers as m;
    use crate::bytecode::KMath;
    match kind {
        KMath::Min2 => m::math_min2(a, b),
        KMath::Max2 => m::math_max2(a, b),
        KMath::Pow2 => m::math_pow(a, b),
        KMath::Imul2 => m::math_imul2(a, b),
        _ => unreachable!("unary Math kind in Math2"),
    }
}

/// `*slot = v` without the drop-glue call when the old value is `undefined`
/// — the state a recycled frame's `this`/`new_target`/`completion` are in.
#[inline(always)]
fn set_value_slot(slot: &mut Value, v: Value) {
    let old = std::mem::replace(slot, v);
    if !matches!(old, Value::Undefined) {
        drop(old);
    } else {
        std::mem::forget(old);
    }
}

/// Release a native call's argument registers (see
/// [`Vm::call_native_at`]): a call has a few arguments at most, so one at a
/// time, without the four-at-a-time walk of [`scrub_registers`].
#[inline(always)]
fn scrub_args(args: &mut [Value]) {
    for slot in args.iter_mut() {
        if slot.may_be_counted() {
            Value::clear(slot);
        } else {
            std::mem::forget(std::mem::replace(slot, Value::Undefined));
        }
    }
}

/// Reset every register to `undefined`. A string, symbol or bigint is
/// released, out of line (if it owns anything: a string stored inline does
/// not); anything else (objects are traced, not counted) is overwritten
/// without looking at what it was, so a slot costs one tag compare and one
/// byte store. Four slots go per step: the walk itself was half of what a
/// slot cost when each one was tested for `undefined` first.
#[inline(always)]
fn scrub_registers(regs: &mut [Value]) {
    #[inline(always)]
    fn scrub(slot: &mut Value) {
        if slot.may_be_counted() {
            Value::clear(slot);
        } else {
            std::mem::forget(std::mem::replace(slot, Value::Undefined));
        }
    }
    let mut quads = regs.chunks_exact_mut(4);
    for quad in &mut quads {
        for slot in quad {
            scrub(slot);
        }
    }
    for slot in quads.into_remainder() {
        scrub(slot);
    }
}

/// The parts of a frame a [`crate::reg::LEAN_FRAME`] function can have
/// used besides its registers. Out of line, so that the usual lean exit
/// (`Vm::recycle_lean_frame`) has only a few fields to reset.
#[inline(never)]
fn clear_lean_frame_parts(frame: &mut Frame) {
    if !frame.args.is_empty() {
        frame.args.clear();
    }
    if !frame.handlers.is_empty() {
        frame.handlers.clear();
    }
    if frame.pending_completion.is_some() {
        frame.pending_completion = None;
    }
    if !frame.finally_parks.is_empty() {
        frame.finally_parks.clear();
    }
    if !frame.enumerators.is_empty() {
        frame.enumerators.clear();
    }
}

/// Clear every register a lean call left stale (`Frame::stale`).
#[inline]
fn clear_stale(f: &mut Frame) {
    if f.stale != 0 {
        clear_stale_cold(f);
    }
}

#[cold]
#[inline(never)]
fn clear_stale_cold(f: &mut Frame) {
    let n = (f.stale as usize).min(f.locals.len());
    scrub_registers(&mut f.locals[..n]);
    f.stale = 0;
}

/// The lean entry's half of `Frame::stale`: reset the registers a function
/// may read before it writes them (`RegProto::entry_init`) to the
/// `undefined` a fresh frame holds: those `mask` names when `n` is at
/// most 64 (`RegProto::entry_mask`), the first `n` otherwise.
#[inline]
fn clear_entry(regs: &mut [Value], n: u16, mask: u64) {
    #[inline(always)]
    fn reset(slot: &mut Value) {
        if slot.may_be_counted() {
            Value::clear(slot);
        } else {
            std::mem::forget(std::mem::replace(slot, Value::Undefined));
        }
    }
    if n <= 64 {
        let regs = &mut regs[..64];
        let mut m = mask;
        while m != 0 {
            reset(&mut regs[m.trailing_zeros() as usize]);
            m &= m - 1;
        }
    } else {
        regs[..n as usize].iter_mut().for_each(reset);
    }
}

/// The parameters a direct call has no argument for: `undefined`, as the
/// argument loads it skipped would have stored (the registers may be
/// stale, see `Frame::stale`).
#[cold]
#[inline(never)]
fn clear_missing_args(regs: &mut [Value], dsts: &[u16]) {
    for dst in dsts {
        Value::put(
            &mut regs[*dst as usize & (REG_WINDOW - 1)],
            Value::Undefined,
        );
    }
}

/// `*slot = Value::Undefined`, skipping the drop-glue call when it already is.
#[inline(always)]
fn clear_value_slot(slot: &mut Value) {
    if !matches!(slot, Value::Undefined) {
        *slot = Value::Undefined;
    }
}

/// A constant-table entry as a `Value` (the body of `Vm::const_val`, as a
/// free function over the table slice the register loop already holds).
#[inline(always)]
pub(crate) fn const_of(consts: &[Const], idx: u32) -> Value {
    match &consts[idx as usize] {
        Const::Undefined => Value::Undefined,
        Const::Null => Value::Null,
        Const::Bool(b) => Value::Bool(*b),
        Const::Number(n) => Value::Number(*n),
        Const::String(s) => Value::String(s.clone()),
        Const::Func(_) => Value::Undefined, // handled by Closure
        Const::BigInt(s) => {
            Value::bigint(parse_string_bigint(s).unwrap_or_else(|| num_bigint::BigInt::from(0)))
        }
    }
}

#[inline]
fn number_arith(x: f64, y: f64, kind: ArithKind) -> Value {
    Value::Number(number_arith_raw(x, y, kind))
}

/// The raw `f64` form of [`number_arith`] — shared with the typed loop
/// kernels (`kernel.rs` / [`Vm::run_kernel_op`]) so kernel arithmetic is
/// bit-identical to the interpreter's Number×Number paths by construction.
/// `inline(always)`: every caller is a hot dispatch arm (the kernel tiers'
/// `Arith`/`ArithK` and their fused forms, the register tier's `Arith`)
/// where `kind` is the op's own immediate. Out of line this was a call plus
/// a second switch on every kernel arithmetic op — ~45% of `arith_loop`'s
/// instructions and ~28% of `checksum`'s; inlined, the switch sits in the
/// arm and the cheap kinds (`Sub`/`Mul`/`Div`/bitwise) are one instruction.
#[inline(always)]
pub(crate) fn number_arith_raw(x: f64, y: f64, kind: ArithKind) -> f64 {
    use crate::vm::{to_int32, to_uint32};
    match kind {
        ArithKind::Sub => x - y,
        ArithKind::Mul => x * y,
        ArithKind::Div => x / y,
        ArithKind::Mod => js_mod(x, y),
        // `**` shares Math.pow's spec special cases (pow(±1, ±Inf) is NaN,
        // pow(x, ±0) is 1 even for NaN x), which `f64::powf` does not honor.
        ArithKind::Pow => crate::builtins::numbers::math_pow(x, y),
        ArithKind::BitAnd => (to_int32(x) & to_int32(y)) as f64,
        ArithKind::BitOr => (to_int32(x) | to_int32(y)) as f64,
        ArithKind::BitXor => (to_int32(x) ^ to_int32(y)) as f64,
        ArithKind::Shl => to_int32(x).wrapping_shl(to_uint32(y) & 31) as f64,
        ArithKind::Shr => to_int32(x).wrapping_shr(to_uint32(y) & 31) as f64,
        ArithKind::UShr => (to_uint32(x) >> (to_uint32(y) & 31)) as f64,
    }
}

// ---- BigInt comparison helpers (relational + loose-equality) ----

/// String relational comparison: lexicographic over UTF-16 code units, per
/// spec. Byte-wise UTF-8 comparison would order by code point instead, which
/// disagrees once an astral character meets a code unit in U+D800..U+FFFF
/// (e.g. "\u{10000}" < "￿" holds in code-unit order).
fn js_string_lt(x: &crate::value::JsString, y: &crate::value::JsString) -> bool {
    // Two flat well-formed strings: UTF-8 bytes order as code points do, and
    // code points order as code units do except between a character at or
    // above U+E000 in the BMP (lead byte 0xEE or 0xEF) and an astral one
    // (lead byte 0xF0 and up). So the first differing byte decides unless
    // one of the two is that high.
    if let (Some(a), Some(b)) = (x.flat_wf_bytes(), y.flat_wf_bytes()) {
        match a.iter().zip(b).find(|(p, q)| p != q) {
            None => return a.len() < b.len(),
            Some((p, q)) if *p < 0xEE && *q < 0xEE => return p < q,
            Some(_) => {}
        }
    }
    x.code_units().cmp(y.code_units()) == std::cmp::Ordering::Less
}

fn bigint_eq_f64(x: &num_bigint::BigInt, y: f64) -> bool {
    if !y.is_finite() || y.fract() != 0.0 {
        return false;
    }
    // y is an integer-valued finite f64; convert it exactly and compare.
    match <num_bigint::BigInt as num_traits::FromPrimitive>::from_f64(y) {
        Some(yb) => *x == yb,
        None => false,
    }
}

fn bigint_eq_str(x: &num_bigint::BigInt, s: &str) -> bool {
    match parse_string_bigint(s) {
        Some(b) => b == *x,
        None => false,
    }
}

/// `bigint < other` (or `other < bigint` when `bigint_left` is false) against an
/// f64. Returns None when the f64 is NaN. The comparison is mathematically
/// exact: converting the BigInt to f64 would round values past 2^53 onto each
/// other. Split the float into integer part + fractional remainder — both
/// exact — and compare the integer parts as BigInts.
fn bigint_cmp_f64(x: &num_bigint::BigInt, y: f64, bigint_left: bool) -> Option<bool> {
    use std::cmp::Ordering;
    if y.is_nan() {
        return None;
    }
    if y.is_infinite() {
        // bigint < +inf is true; bigint < -inf is false (and mirrored).
        let bigint_smaller = y == f64::INFINITY;
        return Some(if bigint_left {
            bigint_smaller
        } else {
            !bigint_smaller
        });
    }
    let trunc = <num_bigint::BigInt as num_traits::FromPrimitive>::from_f64(y.trunc())
        .expect("finite trunc converts exactly");
    let frac = y - y.trunc(); // same sign as y, |frac| < 1
                              // x vs y where y = trunc + frac: integer x differing from trunc decides
                              // outright; equal integer parts leave the sign of frac to decide.
    let x_lt_y = match x.cmp(&trunc) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => frac > 0.0,
    };
    let y_lt_x = match trunc.cmp(x) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => frac < 0.0,
    };
    Some(if bigint_left { x_lt_y } else { y_lt_x })
}

fn bigint_cmp_str(x: &num_bigint::BigInt, s: &str, bigint_left: bool) -> Option<bool> {
    let y = parse_string_bigint(s)?;
    Some(if bigint_left { *x < y } else { y < *x })
}

/// StringToBigInt: trims, parses an integer literal (decimal or 0x/0o/0b), or the
/// empty string as 0. Returns None on failure.
pub fn parse_string_bigint(s: &str) -> Option<num_bigint::BigInt> {
    use num_bigint::BigInt;
    use num_traits::Num;
    let t = s.trim();
    if t.is_empty() {
        return Some(BigInt::from(0));
    }
    let (signed, neg, body) = match t.strip_prefix('-') {
        Some(r) => (true, true, r),
        None => match t.strip_prefix('+') {
            Some(r) => (true, false, r),
            None => (false, false, t),
        },
    };
    // Non-decimal literals (0x/0o/0b) must not carry a sign per StringToBigInt.
    let radix_prefixed = |b: &str| {
        let lower = b.as_bytes().get(1).map(|c| c.to_ascii_lowercase());
        b.starts_with('0') && matches!(lower, Some(b'x') | Some(b'o') | Some(b'b'))
    };
    // The digit run handed to num-bigint must be exactly digits of the radix:
    // its own parser tolerates a leading sign, which would let "++0" or "0x+1"
    // through the StringToBigInt grammar.
    let all_digits = |b: &str, radix: u32| !b.is_empty() && b.chars().all(|c| c.is_digit(radix));
    let parsed = if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        if signed || !all_digits(h, 16) {
            return None;
        }
        BigInt::from_str_radix(h, 16).ok()
    } else if let Some(o) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        if signed || !all_digits(o, 8) {
            return None;
        }
        BigInt::from_str_radix(o, 8).ok()
    } else if let Some(bny) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
        if signed || !all_digits(bny, 2) {
            return None;
        }
        BigInt::from_str_radix(bny, 2).ok()
    } else if radix_prefixed(body) {
        // e.g. a bare "0x" with no digits already handled above; this guards a
        // signed form whose body still looks radix-prefixed.
        return None;
    } else {
        if !all_digits(body, 10) {
            return None;
        }
        BigInt::from_str_radix(body, 10).ok()
    }?;
    Some(if neg { -parsed } else { parsed })
}

impl Value {
    fn same_obj(&self, other: &JsObject) -> bool {
        matches!(self, Value::Object(o) if o.same(other))
    }
}

/// The commonest outcome of a cached named write, small enough to sit inline
/// in the register loop: an ordinary object whose shape is the one the site
/// last saw, with a writable data property at the cached slot, takes the
/// value in place. Exactly the first hit [`Vm::ic_set_prop`] would take (see there
/// for why the shape match covers the writable check); `false` sends the
/// write there.
#[inline(always)]
fn ic_own_store(obj: &Value, ic: &crate::bytecode::IcEntry, value: &Value) -> bool {
    let Value::Object(o) = obj else { return false };
    let mut b = o.borrow_mut();
    if !matches!(b.internal, Internal::Ordinary) || !b.own_shape().is_some_and(|s| ic.own_is(s)) {
        return false;
    }
    match b.own_shaped_kind_at_mut(ic.own_slot.get() as usize) {
        Some(PropertyKind::Data { value: slot }) => {
            Value::put(slot, value.clone());
            true
        }
        Some(PropertyKind::Accessor(_)) => false,
        // The site adds the property to objects of this shape.
        None => crate::ic::mono_add(&mut b, ic, value),
    }
}
