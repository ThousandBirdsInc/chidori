//! The bytecode virtual machine: execution loop, value conversions, property
//! access with prototype chains and accessors, call/construct, and the
//! promise/microtask/async/generator machinery.
//!
//! ## Suspension model
//!
//! `run_frame` executes one call frame. Synchronous calls recurse in Rust
//! (`call`), so a sync callee always returns before control comes back. The only
//! places execution suspends are `await` (async functions) and `yield`
//! (generators), and those opcodes are only ever reached when the suspending
//! frame is the top of the Rust call stack with no sync callee above it.
//! Therefore suspension is just "box the current frame and return `Flow::Suspend`
//! up one level" — no Rust-stack unwinding of sync callees is ever needed, and
//! **no VM state is ever serialized**. Durability lives one layer up in the
//! journal (see `replay.rs`).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use crate::realm::Realm;
use crate::value::*;

/// Result of running a frame to its next boundary.
pub enum Flow {
    Return(Value),
    Throw(Value),
    Suspend(Suspension),
}

pub struct Suspension {
    pub frame: Box<Frame>,
    pub kind: SuspendKind,
}

pub enum SuspendKind {
    Await(Value),
    Yield(Value),
    YieldStar(Value),
    /// Generator paused after its parameter prologue, before the body.
    GeneratorStart,
}

/// A pending non-local completion threaded through `finally` blocks. When a
/// `return`/`break`/`continue`/throw must cross one or more enclosing `finally`
/// regions, the completion is parked here while each finalizer runs; `EndFinally`
/// then resumes it (running the next outer finally, or performing the action when
/// none remain). This is the "completion register" the spec's
/// `UpdateEmpty`/abrupt-completion model needs.
#[derive(Clone)]
pub enum Completion {
    Return(Value),
    Throw(Value),
    /// `break`/`continue`: jump to `target` once finallys down to the target
    /// loop's handler depth (`boundary`) have run.
    Jump {
        target: u32,
        boundary: u32,
    },
}

/// A try/catch/finally region active in a frame.
#[derive(Clone)]
pub struct TryHandler {
    pub catch_ip: Option<u32>,
    pub finally_ip: Option<u32>,
    pub stack_depth: usize,
    /// Number of active `with` scopes when this handler was installed. On an
    /// unwind into the catch/finally, the with-scope stack is restored to this
    /// depth so a `with` body that throws does not leak its environment.
    pub with_depth: usize,
    /// The frame's private-environment chain when this handler was installed,
    /// restored on unwind (a class definition that throws mid-evaluation must
    /// not leak its private scope).
    pub priv_env: Option<Rc<crate::value::PrivateEnv>>,
    /// A `yield*` delegation handler: it catches only EXTERNAL `.throw()`
    /// resumptions (to forward them to the inner iterator). The async-generator
    /// machinery's internal await-of-yielded-value rejection sets the frame's
    /// one-shot skip flag, which makes the unwind pass this handler by.
    pub delegation: bool,
    /// `yield*` return delegation: a `.return(v)` resumption unwinding across
    /// this handler jumps here (with `v` pushed) instead of completing the
    /// generator, so the loop can call the inner iterator's `return` method.
    pub delegation_return_ip: Option<u32>,
    /// `Frame::finally_parks` depth when this handler was installed: an
    /// unwind into this handler discards the parked completions of any inner
    /// finalizer regions it aborts.
    pub finally_parks_depth: usize,
}

/// A single call frame. Self-contained (own operand stack + locals) so that a
/// suspended async/generator frame can be frozen in memory and resumed later.
pub struct Frame {
    pub func: Rc<BytecodeFunction>,
    pub ip: usize,
    pub stack: Vec<Value>,
    pub locals: Vec<Value>,
    pub cells: Vec<Rc<RefCell<Value>>>,
    pub this: Value,
    pub new_target: Value,
    pub handlers: Vec<TryHandler>,
    /// A non-local completion parked while enclosing `finally` blocks run. See
    /// [`Completion`] and `Op::EndFinally`.
    pub pending_completion: Option<Completion>,
    /// One entry per ACTIVE finalizer region (pushed by `Op::EnterFinally`,
    /// popped by `Op::EndFinally`): the completion that routed control into
    /// that finalizer (`None` on the normal path). A stack, because
    /// finalizers nest — an inner region completing normally must not steal
    /// an outer region's parked completion.
    pub finally_parks: Vec<Option<Completion>>,
    /// Set when resuming a suspended frame with a rejection: raised at loop top.
    pub pending_throw: Option<Value>,
    /// Source position of the throw currently unwinding through this frame's
    /// `finally` blocks. Captured when the throw is first dispatched so the
    /// frame it ultimately exits is attributed to the ORIGINAL throw site,
    /// not the `EndFinally` / `IteratorClose` op that re-raised the parked
    /// completion (e.g. a throw inside a `for-of` body, whose iterator-close
    /// finalizer otherwise pins the frame to the loop's last op). Cleared
    /// when a `catch` handles the throw.
    pub unwind_pos: Option<u32>,
    /// Set when resuming a suspended generator via `.return(v)`: dispatched as a
    /// `Return` completion at loop top so enclosing `finally` blocks run.
    pub pending_return: Option<Value>,
    /// `arguments`-style raw args retained when the function uses `arguments`.
    pub args: Vec<Value>,
    /// The function OBJECT being executed (when known) — `arguments.callee`
    /// for mapped (sloppy, simple-params) arguments objects.
    pub func_obj: Option<JsObject>,
    /// Active `using`-declaration dispose capabilities, innermost last. Each
    /// entry is the (resource, disposeMethod) stack recorded by
    /// `TrackDisposable` and run (in reverse) by `DisposeScope`.
    pub dispose_scopes: Vec<Vec<(Value, Value)>>,
    /// Completion value for script-level evaluation (eval result).
    pub completion: Value,
    /// for-in enumerator stacks (key lists with cursor).
    /// Active for-in enumerators: (snapshot keys, cursor, target, guard). The
    /// target lets each step skip keys deleted since the snapshot (spec
    /// EnumerateObjectProperties never yields a deleted-but-unvisited key);
    /// the guard (when the snapshot resolved every key in the target's own
    /// shape) turns that per-key liveness walk into one shape-identity check.
    pub enumerators: Vec<(Vec<JsString>, usize, Option<JsObject>, Option<ForInGuard>)>,
    /// Active `with` scope objects (innermost last). An unqualified identifier
    /// inside a `with` block resolves against these (honoring @@unscopables)
    /// before falling through to the lexical/global binding.
    pub with_scope: Vec<JsObject>,
    /// JS-level trace token for this activation (see [`crate::trace`]). Set at
    /// `on_enter`; rides the frame across suspend/resume so the matching exit is
    /// attributed correctly even when async resumption is non-LIFO. `None` when
    /// no trace sink is installed.
    pub trace_token: Option<u64>,
    /// One-shot: the next throw dispatched in this frame skips `delegation`
    /// try-handlers (see [`TryHandler::delegation`]). Set when an async
    /// generator's internal await of a yielded value rejects — that abrupt
    /// completion propagates out of a `yield*` rather than being delegated to
    /// the inner iterator's `throw`.
    pub skip_delegation_throw: bool,
    /// Nonzero while the frame runs a call the register loop entered on its
    /// lean path: the function's `RegProto::lean` class, which says what of
    /// the frame its code can have touched and so what leaving it scrubs.
    /// Zero in every pooled, suspended or imaged frame.
    pub lean: u8,
    /// While the frame is parked under a call the register loop entered:
    /// the register that call's result goes to (the call op's `dst`), so
    /// the return writes it without looking the op up again. Meaningless
    /// at any other time.
    pub ret_dst: u16,
    /// How many leading registers may still hold values of an earlier
    /// activation: `locals[stale..]` hold `undefined`. A lean call
    /// (`Frame::lean`) clears nothing when it leaves; the next lean callee
    /// clears what it reads before writing (`RegProto::entry_init`) and
    /// writes everything else before reading it. A frame taken from the
    /// pool for anything else is cleared (`Vm::take_frame`), and so is every
    /// pooled frame at the start of a collection: the pool is not traced,
    /// so a stale object handle the collector did not see is never traced
    /// (or read) after its object may have been reclaimed.
    pub stale: u16,
    /// The caller this frame's call parked, while the register loop runs
    /// the frame as that call's callee: the loop keeps the callers of the
    /// frame it is running as a chain through this field, where the
    /// collector reaches them from the running (or `gc_parked`) frame at
    /// its head. `None` at any other time.
    pub caller: Option<Box<Frame>>,
    /// For functions containing direct `eval`: the object holding sloppy
    /// eval-introduced `var`s (also pushed as the outermost with-scope, so
    /// dynamic name ops and nested closures resolve them). `None` elsewhere.
    pub eval_vars: Option<JsObject>,
    /// The active PrivateEnvironment chain: seeded from the closure's captured
    /// chain, pushed/popped by class definitions evaluating in this frame.
    pub priv_env: Option<Rc<crate::value::PrivateEnv>>,
}

/// Snapshot-time proof that a for-in enumerator's keys all live in the
/// target's own shape: while the target's shape stays pointer-identical (a
/// shape is an exact key list: adding a key mints a new shape, and deleting
/// one moves to another shape or to dictionary mode), every snapshot key
/// still exists, so `for_in_next` can skip the per-key prototype-chain
/// liveness walk. `slots[i]` is the
/// target's slot index for `keys[i]`, feeding the [`ForInHint`] that serves
/// the classic `obj[k]` read in the loop body as a direct slot load.
pub struct ForInGuard {
    pub(crate) shape: Rc<crate::shape::Shape>,
    /// `true` when the snapshot came from the shape's cached plan, where
    /// key `i` IS slot `i` — then `slots` stays empty and the enumeration
    /// costs no per-object allocation at all.
    pub(crate) identity: bool,
    pub(crate) slots: Vec<u32>,
}

/// The most recent guarded `for_in_next` step: object identity, the shape
/// it had, the key yielded, and that key's slot. `elem_get` consults it so
/// the `obj[k]` immediately following a for-in step reads the slot directly
/// — every field is re-verified at use (object pointer, current shape
/// pointer, key equality, plain data slot), so a stale hint can only miss,
/// never mis-read. Purely an accelerator: never serialized, cleared when
/// the enumerator pops.
pub(crate) struct ForInHint {
    pub(crate) obj: JsObject,
    pub(crate) shape: Rc<crate::shape::Shape>,
    pub(crate) key: JsString,
    pub(crate) slot: u32,
}

/// Promise internal state.
pub struct PromiseData {
    pub state: PromiseState,
    pub fulfill_reactions: Vec<Reaction>,
    pub reject_reactions: Vec<Reaction>,
    /// Whether this promise has been handled (to suppress unhandled-rejection).
    pub handled: bool,
    /// If this is a host-effect promise, its operation id.
    pub host_id: Option<u64>,
}

#[derive(Clone)]
pub enum PromiseState {
    Pending,
    Fulfilled(Value),
    Rejected(Value),
}

/// A reaction registered on a promise: either run JS callbacks (`.then`) or
/// resume a suspended async frame.
pub enum Reaction {
    /// `.then(onFulfilled, onRejected)` style: capability + handler.
    Then {
        handler: Option<Value>,      // the JS callback, or None for passthrough
        result_capability: JsObject, // the dependent promise
        is_reject: bool,
    },
    /// Resume an async function frame when its awaited promise settles. The
    /// frame is shared (in a take-once cell) between the fulfill and reject
    /// reactions so whichever settlement fires reclaims it.
    AsyncResume {
        frame: Rc<RefCell<Option<Box<Frame>>>>,
        own_promise: JsObject, // the async function's result promise
        is_reject: bool,
    },
}

/// One pending async-generator request (`next`/`return`/`throw`): the resume
/// kind, its argument, and the promise that this request settles. Async
/// generators serialize concurrent requests through the queue rather than
/// rejecting re-entrant calls (AsyncGeneratorQueue).
pub struct AsyncGenRequest {
    pub kind: crate::generator::ResumeKind,
    pub value: Value,
    pub result: JsObject,
}

/// Generator/async-generator state.
pub struct GeneratorData {
    pub state: GeneratorState,
    /// Whether this is an *async* generator (`async function*`). Sync and async
    /// generators share `Internal::Generator`; the prototype `next`/`return`/
    /// `throw` methods use this to reject/throw on a mismatched `this`.
    pub is_async: bool,
    /// Async-generator request queue. `next`/`return`/`throw` enqueue a request
    /// and a step is driven only when the generator is not already running; a
    /// completing step pops the front request and drains the next. Always empty
    /// for sync generators.
    pub queue: VecDeque<AsyncGenRequest>,
}

pub enum GeneratorState {
    SuspendedStart(Box<Frame>),
    SuspendedYield(Box<Frame>),
    Executing,
    Completed,
}

/// A queued microtask.
pub enum Microtask {
    /// Run a promise reaction with a settled value.
    Reaction { reaction: Reaction, argument: Value },
    /// A plain callback job (e.g. queueMicrotask).
    Job(Box<dyn FnOnce(&mut Vm) -> Result<(), Value>>),
}

impl Microtask {
    /// A plain callback job. Like a native function, the closure may not
    /// capture a bare object handle (see [`crate::gc::Rooted`]).
    pub fn job(
        f: impl FnOnce(&mut Vm) -> Result<(), Value> + std::panic::UnwindSafe + 'static,
    ) -> Microtask {
        Microtask::Job(Box::new(f))
    }
}

/// Outcome of draining the microtask queue.
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    Completed,
    BlockedOnHost(u64),
}

/// One binding of the realm's global declarative environment (script-level
/// `let`/`const`/`class`). See [`Vm::global_lexicals`].
pub struct GlobalLexical {
    /// The live cell — shared with the declaring script's frame, so
    /// in-script cell stores and cross-script global reads observe one
    /// binding. `Value::Uninitialized` while in the TDZ.
    pub cell: std::rc::Rc<RefCell<Value>>,
    pub is_const: bool,
}

/// See [`Vm::coll_cursors`].
#[derive(Default)]
pub(crate) struct CollCursors {
    by_coll: std::collections::HashMap<
        usize,
        Vec<std::rc::Weak<std::cell::Cell<usize>>>,
        std::hash::BuildHasherDefault<crate::fxhash::FxHasher>,
    >,
    added: usize,
    sweep_at: usize,
}

pub struct Vm {
    pub realm: Realm,
    pub microtasks: VecDeque<Microtask>,
    pub symbol_counter: u64,
    /// Monotonic allocator for [`crate::value::PrivateName::id`] — one fresh
    /// id per private name per class definition *evaluation*.
    pub private_name_counter: u64,
    pub call_depth: usize,
    pub max_call_depth: usize,
    /// Pending host operations (id -> promise object) awaiting resolution.
    pub pending_host: indexmap::IndexMap<u64, JsObject>,
    /// Monotonic host-op id allocator.
    pub next_host_id: u64,
    /// Host-effect dispatch + journal hook (installed by the replay runtime).
    pub host: Option<Box<dyn crate::host::HostDispatch>>,
    /// Collected console output (for tests / capture).
    pub console_log: Vec<String>,
    /// The `new.target` for the native-constructor hook currently being
    /// invoked, stashed by `construct_inner` immediately before the call.
    /// Only hooks that need it (the abstract `Iterator` constructor) read
    /// it; it is overwritten on every native construct, so stale values are
    /// never observed.
    pub(crate) native_new_target: Option<Value>,
    /// Unhandled rejections detected during the last drain.
    pub unhandled_rejections: Vec<Value>,
    /// PRNG state for `Math.random` when no host RNG is installed. Deterministic
    /// seed keeps pure-engine runs reproducible; the replay layer routes
    /// randomness through a host effect instead (determinism contract).
    pub rng_state: u64,
    /// Optional opcode budget. `None` = unlimited (default). When set, each
    /// executed opcode decrements it; exhaustion throws a RangeError. Used to
    /// bound runaway loops in conformance/untrusted execution.
    pub op_budget: Option<u64>,
    /// Optional cooperative-cancellation flag polled by the interpreter loop.
    /// When another thread sets it `true`, execution unwinds promptly with an
    /// uncatchable throw. Used by the conformance runner's per-test timeout so a
    /// slow test stops grinding instead of being abandoned to leak a CPU core.
    pub interrupt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Wrapping counter so [`Vm::native_tick`] only polls the interrupt flag
    /// every 256 iterations (same cadence as the interpreter loop).
    pub(crate) native_poll: u32,
    /// Source position (byte offset) of the op the currently-propagating
    /// exception left its frame at. Written by the interpreter tiers at every
    /// `Flow::Throw` exit, consumed (`take`n) by `run_frame` when it records
    /// that frame on the error's `.stack` — so the innermost frame reports
    /// its throw site and each outer frame its call site, not the function's
    /// definition line. `None` between unwinds and for tiers/exits that carry
    /// no position (which then fall back to the definition site).
    pub(crate) throw_pos: Option<u32>,
    /// Module evaluation: when set, `run_frame` snapshots the final cell vector of
    /// the frame whose proto pointer matches, into `module_capture`. This lets the
    /// module linker recover a module's top-level binding cells (its live exports)
    /// after its body runs, since `InitCell` replaces cell `Rc`s during execution.
    pub module_capture_proto: Option<std::rc::Rc<crate::bytecode::FuncProto>>,
    pub module_capture: Option<Vec<std::rc::Rc<std::cell::RefCell<Value>>>>,
    /// Optional JS-level trace observer. When installed, the VM notifies it on
    /// every function enter/exit/suspend/resume (see [`crate::trace`]). A pure
    /// write-only side channel — never read back, never affects execution or
    /// replay. `None` (default) makes tracing a single predictable-not-taken
    /// branch per call.
    pub trace_sink: Option<Box<dyn crate::trace::TraceObserver>>,
    /// Host hook for dynamic `import(specifier)`. Receives the coerced specifier
    /// string and must load/link/evaluate the module, returning its namespace
    /// object (`Err` is the thrown error value, which rejects the `import()`
    /// promise). Installed by hosts that can load modules (the test262 runner,
    /// the chidori module loader); when absent, `import()` rejects with a
    /// TypeError.
    pub dynamic_import: Option<std::rc::Rc<dyn Fn(&mut Vm, &str) -> Result<Value, Value>>>,
    /// The live module registry, when the host keeps one (the test262 runner,
    /// module-loading embedders). Async module completion callbacks resolve
    /// importer keys against this LIVE registry — a snapshot captured when an
    /// async body started may predate modules a later dynamic `import()`
    /// linked as waiters.
    pub module_registry: Option<std::rc::Rc<RefCell<crate::module::ModuleRegistry>>>,
    /// Spec `[[ModuleAsyncEvaluationCount]]`: orders modules that transition to
    /// evaluating-async (relative order is observable via ancestor execution).
    pub(crate) module_async_order: u64,
    /// Deterministic clock backing `Date.now()` / `new Date()`: no host time is
    /// ever read (replay stays exact); instead every read advances the counter
    /// by 1ms, so code polling `Date.now()` for elapsed time makes progress.
    pub(crate) clock_ms: f64,
    /// Identity of this VM's heap: every object it owns carries this id,
    /// and the collector ignores objects that carry another (see
    /// [`crate::gc`]).
    pub(crate) heap_id: u32,
    /// Every object this VM owns, plus its free slots.
    pub(crate) gc_lists: RefCell<crate::gc::HeapLists>,
    /// The current mark epoch: an object is marked when its slot carries it.
    pub(crate) gc_epoch: std::cell::Cell<u32>,
    /// Objects allocated since the last collection; drives the automatic
    /// trigger.
    pub(crate) gc_allocs_since_collect: std::cell::Cell<usize>,
    /// Allocation count at which a collection becomes due. Re-armed after
    /// every collection to `max(floor, live)`, so collection work stays
    /// amortized O(1) per allocation even as the live heap grows.
    pub(crate) gc_auto_threshold: std::cell::Cell<usize>,
    /// Automatic collection (default ON): at interpreter safepoints and
    /// between microtasks once enough has been allocated.
    pub gc_auto: bool,
    /// A collection is due: the next safepoint that is allowed to collect
    /// does.
    pub(crate) gc_due: std::cell::Cell<bool>,
    /// Number of Rust activations on the stack that may hold object handles
    /// the collector cannot see (native functions, and every call into the
    /// interpreter that is not an audited collectable path). No collection
    /// runs while it is non-zero.
    pub(crate) gc_block: u32,
    /// Depth of collectable entry points (script/module evaluation, the
    /// microtask drain). Non-zero means VM code, not the embedder, is
    /// allocating.
    pub(crate) gc_entry_depth: u32,
    /// Interpreter frames currently running on the Rust stack, one per
    /// activation of a frame loop. (The callers a register loop holds on
    /// its current frame's `Frame::caller` chain are not counted: they
    /// are reachable from that frame.)
    pub(crate) gc_running_frames: usize,
    /// Running frames that parked themselves across a collectable call so
    /// the collector can trace them. A collection requires every running
    /// frame but the one at the safepoint to be here.
    #[expect(
        clippy::vec_box,
        reason = "frames are moved in and out per call; boxing keeps that a pointer move"
    )]
    pub(crate) gc_parked: Vec<Box<Frame>>,
    /// Values pinned across a collectable call by the Rust code making it.
    pub(crate) gc_temp_roots: Vec<Value>,
    /// Objects pinned for the embedder (see [`Vm::release_host_roots`]).
    pub(crate) host_roots: RefCell<Vec<JsObject>>,
    /// Module records of every graph the embedder has linked: the registry
    /// itself lives outside the VM, so its records are pinned here.
    pub(crate) host_module_roots: Vec<Rc<RefCell<crate::module::ModuleRecord>>>,
    /// Stress-testing interval (see [`Vm::set_gc_stress`]); 0 when off.
    pub(crate) gc_stress: usize,
    /// Collections completed / abandoned (diagnostics).
    pub(crate) gc_collections: std::cell::Cell<u64>,
    pub(crate) gc_aborted: std::cell::Cell<u64>,
    /// Value cells (`Rc<RefCell<Value>>`) held OUTSIDE the VM — e.g. a host's
    /// `ModuleRecord` cells — that also appear as closure upvalues inside it.
    /// The collector treats their contents as roots; without registration,
    /// an object reachable only through such a shared cell could be collected
    /// while the host can still reach it.
    pub gc_cell_roots: Vec<std::rc::Rc<RefCell<Value>>>,
    /// The realm's global *declarative* environment: script-level `let` /
    /// `const` / `class` bindings, shared across every script this VM runs
    /// (`$262.evalScript`, successive `eval_script` calls). Keys shadow
    /// global-object properties for unqualified name resolution; cells start
    /// `Uninitialized` (TDZ) and are registered in `gc_cell_roots`.
    pub global_lexicals: std::collections::HashMap<String, GlobalLexical>,
    /// The deterministic prefix a VM image is written against (see
    /// [`crate::image`]): every object, binding cell and symbol that existed
    /// when [`Vm::mark_image_baseline`] ran, numbered so an image can refer to
    /// them by id instead of serializing them. `None` until marked — imaging
    /// is opt-in and costs nothing when unused.
    pub(crate) image_baseline: Option<Box<crate::image::Baseline>>,
    /// Compilation units whose `FuncProto` trees an image may address. The
    /// embedder registers each one it evaluates; restore must register the
    /// same keys, in the same order, compiled from the same source.
    pub(crate) image_units: Vec<crate::image::ImageUnit>,
    /// Classifier consulted when a `chidori` host effect's dispatch FAILS:
    /// `true` means the failure is a *suspension* (the durable host parked the
    /// run), so the effect yields a pending host promise instead of throwing.
    /// The VM then blocks on that op — a quiescent, imageable point — instead
    /// of unwinding through JS with the host's error. `None` (the default)
    /// leaves every failure a thrown error, which is why hosts that do not opt
    /// in behave exactly as before.
    pub effect_suspend: Option<std::rc::Rc<dyn Fn(&str, &str) -> bool>>,
    /// Host ops parked by [`Self::effect_suspend`], in park order:
    /// `(op id, effect name, the failure text that classified as a suspension)`.
    /// Never restored from an image — a restoring VM starts with none, so its
    /// effects dispatch live again.
    pub suspended_effects: Vec<(u64, String, String)>,
    /// Per-realm tagged-template cache: `(FuncProto pointer, template index)`
    /// -> the cached frozen template object (spec GetTemplateObject). A shared
    /// proto is the same Parse Node, so all closures over it reuse one object.
    pub template_cache: std::collections::HashMap<(usize, u32), JsObject>,
    /// Free-list of recycled `Vec<Value>` buffers. Every call frame allocates an
    /// operand stack, a locals vector, and an args vector; on synchronous frame
    /// exit those buffers are cleared and returned here so the next (often
    /// immediately recursive) call reuses the allocation instead of hitting the
    /// allocator three times. Recursion makes the access pattern naturally LIFO.
    /// Best-effort: a suspended (generator/async) frame keeps its buffers, and
    /// the list is size-capped so it never grows without bound.
    pub(crate) value_vec_pool: Vec<Vec<Value>>,
    /// Free-list of binding cells, and of the per-frame `Vec` that holds them.
    /// A cell is recycled ONLY when its `Rc::strong_count` is 1 — proof that no
    /// closure, upvalue, mapped-arguments alias, or module link still sees it —
    /// so reuse is unobservable by construction: a pooled cell is reachable
    /// from nowhere. Cleared to `Undefined` on recycle so no value's lifetime
    /// is extended by the pool. Kills the dominant malloc/free traffic of the
    /// call path (one heap allocation per binding per call).
    pub(crate) cell_pool: Vec<Rc<RefCell<Value>>>,
    /// Shared placeholder filling the cell-vec slots of LOCALIZED bindings
    /// (see `localize.rs`): those indices are never dereferenced (their ops
    /// were rewritten to `frame.locals`), so one `Rc` bump replaces a pooled
    /// cell per slot. Its strong count is always > 1, so `recycle_cell` can
    /// never pull it into the pool.
    pub(crate) dummy_cell: Rc<RefCell<Value>>,
    /// Free-list of whole call frames. A synchronously-finished frame is
    /// scrubbed (every value-bearing field cleared, so the pool never extends
    /// a value's lifetime; the one exception is the registers a lean call
    /// leaves, see `Frame::stale`) and parked here BOXED; the next call pops it and
    /// re-initializes the fields in place. This keeps the operand-stack /
    /// locals / cells / args buffer *capacities* attached to the frame across
    /// calls (no per-call pool round-trips for four buffers) and makes every
    /// frame move — into `run_frame`, into a `Suspension` — a pointer move
    /// instead of a ~400-byte memcpy. Suspended frames simply keep their box
    /// (a pool miss, never a leak).
    ///
    /// The boxing is the point (frames circulate as `Box<Frame>` through
    /// `run_frame` and `Suspension`); a `Vec<Frame>` pool would re-move the
    /// ~400-byte struct on every round-trip.
    #[allow(clippy::vec_box)]
    pub(crate) frame_pool: Vec<Box<Frame>>,
    /// Recycled frames of stack-tier functions (generators, async functions
    /// and whatever the register translator declined). Kept apart from
    /// [`Vm::frame_pool`]: a register-tier frame carries a full
    /// `reg::REG_WINDOW` register file, a stack-tier frame an exact-size
    /// one, and sharing a pool would shrink and regrow it on every
    /// alternation.
    #[allow(clippy::vec_box)]
    pub(crate) stack_frame_pool: Vec<Box<Frame>>,
    /// Placeholder function installed in a pooled frame's `func` slot so the
    /// pool holds no live `BytecodeFunction` (whose upvalues/home object would
    /// otherwise outlive their frame). Shared, empty, never executed.
    pub(crate) dummy_bf: Rc<BytecodeFunction>,
    /// Scratch register file for the typed loop kernels (`kernel.rs`): reused
    /// across activations so entering a kernel allocates nothing. Kernels
    /// never nest (a region containing a `LoopKernel` op is not kernelized),
    /// and the generic interpreter running under a kernel's fallback path
    /// never touches this, so one buffer per Vm suffices. GROW-ONLY: the
    /// buffer keeps its high-water length across activations and is never
    /// re-zeroed — stale `f64`s are unreadable (every register is either
    /// loaded at entry or store-before-read by translation proof), and
    /// zero-filling deep recursion windows per outer call was measurable.
    /// Opt-in switch for the Cranelift kernel JIT (`jit` feature; see
    /// `crate::jit` and docs/cranelift-jit.md). Default OFF even when the
    /// feature is compiled in — the tier runs only when an embedder (the
    /// `chidori-js-jit` binary, the differential tests) flips this. When on,
    /// eligible kernels execute as native code between the ordinary entry
    /// guard and exit materialization; everything else is unchanged.
    #[cfg(feature = "jit")]
    pub jit_enabled: bool,
    /// Switch for the template native tier (`native` feature; see
    /// `crate::native`). ON by default when the feature is compiled in.
    #[cfg(feature = "native")]
    pub native_enabled: bool,
    pub(crate) kernel_regs: Vec<f64>,
    /// Scratch cache of the array-base objects for the active kernel (see
    /// `kernel_regs`); cleared after every activation so the pool never
    /// extends an object's lifetime.
    pub(crate) kernel_objs: Vec<crate::value::JsObject>,
    /// Pooled entry-resolved property-slot indices for kernel
    /// `LoadProp`/`StoreProp` (see `KProp`).
    pub(crate) kernel_prop_slots: Vec<u32>,
    /// Pooled entry-verified closure callees for kernel `CallKernel`:
    /// (callee function, register-window base).
    pub(crate) kernel_callees: Vec<(std::rc::Rc<crate::value::BytecodeFunction>, u32)>,
    /// Cached recursion-family resolutions for the windowed recursive-kernel
    /// executor (see `exec::RecFamily`): resolving a family allocates tables
    /// and walks member code, which dominated shallow recursions when paid
    /// per outer call. Bounded; validated per activation; a pure perf cache
    /// (hit vs miss is unobservable).
    /// Boxed so the per-call take/park moves a pointer, not the fat struct
    /// (`take_rec_family` swap-removes and re-pushes one entry per outer
    /// recursive call — that move was measurable on shallow-hot recursion).
    #[expect(
        clippy::vec_box,
        reason = "entries are moved OUT and back per call; boxing keeps that a pointer move"
    )]
    pub(crate) rec_families: Vec<Box<crate::exec::RecFamily>>,
    /// Pooled (caller, return-pc, dst, window) stack for
    /// `run_fn_kernel_rec`; parked empty.
    pub(crate) rec_calls: Vec<(u8, u16, u16, u32)>,
    /// Pooled key buffers for `for-in` enumerators (`for_in_keys`): a
    /// glue-code loop that for-ins a fresh object per iteration otherwise
    /// pays a malloc/free per loop entry just to hold the keys. Parked
    /// CLEARED at `ForInPop` (best-effort: an unwound frame drops its
    /// enumerators without parking — a pool miss, never a stale key). Pure
    /// perf: only the buffer allocation is reused. Bounded.
    pub(crate) forin_pool: Vec<Vec<crate::value::JsString>>,
    /// Live Map/Set iteration positions, by collection (`ptr_id`). Storage
    /// compacts on delete, so a position past a deleted entry must move
    /// back one, or the entry after it would be skipped; a `clear` sends
    /// every position back to the start. Iterators and `forEach` hold the
    /// cells; entries here are weak and swept as they die
    /// ([`Vm::coll_cursor`]).
    pub(crate) coll_cursors: RefCell<CollCursors>,
    /// The last guarded for-in step's (object, key, slot) — see
    /// [`ForInHint`]. `Cell` because `for_in_next` publishes it under
    /// `&self`; fully re-verified at every use, cleared at `ForInPop` and
    /// before cycle collection.
    pub(crate) forin_hint: std::cell::Cell<Option<ForInHint>>,
    /// Cached property-adding writes through a computed string key (see
    /// [`crate::ic::KeyedAdd`]). Empty until the first such write.
    pub(crate) keyed_adds: Vec<Option<crate::ic::KeyedAdd>>,
    /// Answers to "where does this shape hold this string key" (see
    /// [`crate::ic::StrFind`]).
    pub(crate) str_finds: Box<[Option<crate::ic::StrFind>; crate::ic::STR_FINDS]>,
    /// Pinned STRING bases for the active loop-kernel activation (mirrors
    /// `kernel_objs`); cleared after every activation so the pool never
    /// extends a string's lifetime.
    pub(crate) kernel_strs: Vec<crate::value::JsString>,
    /// Cross-parse JSON object-key intern cache: repeated `JSON.parse` of
    /// same-shaped documents (the poll/roundtrip pattern) reuses one
    /// `Rc<str>` per distinct key instead of allocating it per parse. Pure
    /// perf: only the ALLOCATION IDENTITY of key strings is shared — content,
    /// insertion order, and everything observable are unchanged. Bounded
    /// (cleared at capacity), never serialized.
    pub(crate) json_keys: std::collections::HashMap<
        Box<str>,
        crate::value::PropertyKey,
        std::hash::BuildHasherDefault<crate::fxhash::FxHasher>,
    >,
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

impl Vm {
    pub fn new() -> Vm {
        let mut vm = Vm {
            realm: Realm::placeholder(),
            microtasks: VecDeque::new(),
            symbol_counter: 1,
            private_name_counter: 1,
            call_depth: 0,
            max_call_depth: 2000,
            pending_host: indexmap::IndexMap::new(),
            next_host_id: 1,
            host: None,
            console_log: Vec::new(),
            native_new_target: None,
            unhandled_rejections: Vec::new(),
            rng_state: 0x2545F4914F6CDD1D,
            op_budget: None,
            interrupt: None,
            native_poll: 0,
            throw_pos: None,
            module_capture_proto: None,
            module_capture: None,
            trace_sink: None,
            dynamic_import: None,
            module_registry: None,
            module_async_order: 0,
            clock_ms: 0.0,
            heap_id: Vm::new_heap_id(),
            gc_lists: RefCell::new(crate::gc::HeapLists::default()),
            gc_epoch: std::cell::Cell::new(0),
            gc_allocs_since_collect: std::cell::Cell::new(0),
            gc_auto_threshold: std::cell::Cell::new(crate::gc::GC_AUTO_FLOOR),
            gc_auto: true,
            gc_due: std::cell::Cell::new(false),
            gc_block: 0,
            // Realm construction is VM code: nothing it allocates is pinned
            // for the embedder.
            gc_entry_depth: 1,
            gc_running_frames: 0,
            gc_parked: Vec::new(),
            gc_temp_roots: Vec::new(),
            host_roots: RefCell::new(Vec::new()),
            host_module_roots: Vec::new(),
            gc_stress: 0,
            gc_collections: std::cell::Cell::new(0),
            gc_aborted: std::cell::Cell::new(0),
            gc_cell_roots: Vec::new(),
            global_lexicals: std::collections::HashMap::new(),
            image_baseline: None,
            image_units: Vec::new(),
            effect_suspend: None,
            suspended_effects: Vec::new(),
            template_cache: std::collections::HashMap::new(),
            value_vec_pool: Vec::new(),
            cell_pool: Vec::new(),
            dummy_cell: Rc::new(RefCell::new(Value::Undefined)),
            frame_pool: Vec::new(),
            stack_frame_pool: Vec::new(),
            #[cfg(feature = "jit")]
            jit_enabled: false,
            #[cfg(feature = "native")]
            native_enabled: true,
            kernel_regs: Vec::new(),
            kernel_objs: Vec::new(),
            kernel_prop_slots: Vec::new(),
            kernel_callees: Vec::new(),
            rec_families: Vec::new(),
            rec_calls: Vec::new(),
            forin_pool: Vec::new(),
            coll_cursors: RefCell::default(),
            forin_hint: std::cell::Cell::new(None),
            keyed_adds: Vec::new(),
            str_finds: Box::new(std::array::from_fn(|_| None)),
            kernel_strs: Vec::new(),
            json_keys: std::collections::HashMap::default(),
            dummy_bf: Rc::new(BytecodeFunction {
                proto: Rc::new(crate::bytecode::FuncProto::empty(
                    "",
                    crate::bytecode::FuncKind::Normal,
                ))
                .into(),
                upvalues: crate::value::Upvalues::new(),
                home_object: None,
                is_class_ctor: false,
                captured_with: Vec::new(),
                captured_priv_env: None,
            }),
        };
        crate::realm::init_realm(&mut vm);
        // The placeholder realm's intrinsic objects were created before the VM
        // existed; adopt them so the collector owns the full heap.
        for o in vm.realm.object_roots() {
            vm.track_object(&o);
        }
        vm.gc_entry_depth = 0;
        if let Some(n) = crate::gc::stress_interval_from_env() {
            vm.set_gc_stress(n);
        }
        vm
    }

    /// Compile and run `src` as a top-level SCRIPT in this realm (the host
    /// `$262.evalScript` hook): global `var`/function declarations create
    /// global-object bindings. A compile error becomes a thrown SyntaxError;
    /// the completion value is returned.
    pub fn eval_script(&mut self, src: &str) -> Result<Value, Value> {
        let proto = crate::compiler::compile_script(src)
            .map_err(|e| self.throw_syntax(e.trim_start_matches("SyntaxError: ")))?;
        let func = self.make_closure(std::rc::Rc::new(proto), Vec::new());
        self.call_entry(Value::Object(func), Value::Undefined, &[])
    }

    // -----------------------------------------------------------------
    // VM images (see `crate::image`)
    // -----------------------------------------------------------------

    /// Freeze the current object graph as the image baseline: everything
    /// reachable right now becomes referenceable by id, and only what happens
    /// afterwards is serialized. Call this once the VM is in the state the
    /// restoring side can reproduce for free — fresh realm plus whatever
    /// preludes/polyfills the embedder always evaluates — and before any
    /// durable program runs.
    ///
    /// Cost is one walk of the realm; nothing else in the engine changes
    /// behavior, so a VM that never images pays nothing.
    pub fn mark_image_baseline(&mut self) {
        // Lazily-installed builtin sections (`Date`, `RegExp`, `Intl`, …) sit
        // behind self-replacing stubs until first touched. If a section were
        // installed *after* this point its function objects would be
        // post-baseline, and imaging a program that merely called `new Date()`
        // would fail on a native closure. Materialize every section now so the
        // baseline is complete and — just as important — identical on the
        // restoring side, which does not execute the program and so would
        // otherwise install a different subset.
        //
        // The cost is giving up lazy realm construction for VMs that image.
        // That is a one-time build cost per VM, traded against making resume
        // O(live state); the lazy path is unchanged for everyone else.
        let global = self.realm.global;
        crate::builtins::materialize_all_lazy(self, &global);
        let baseline = crate::image::build_baseline(self);
        self.image_baseline = Some(Box::new(baseline));
    }

    /// How many objects the baseline numbered (diagnostics, tests).
    pub fn image_baseline_object_count(&self) -> usize {
        self.image_baseline.as_ref().map_or(0, |b| b.object_count())
    }

    /// Whether [`Self::mark_image_baseline`] has run.
    pub fn has_image_baseline(&self) -> bool {
        self.image_baseline.is_some()
    }

    /// Digest of the baseline walk. Two VMs that agree here can exchange
    /// images; the restore path checks it and refuses otherwise.
    pub fn image_baseline_digest(&self) -> Option<u64> {
        self.image_baseline.as_ref().map(|b| b.digest())
    }

    /// Register a compilation unit so closures over its code can be imaged.
    /// `key` identifies the source (a content hash is the obvious choice);
    /// restore must register the same keys in the same order.
    pub fn register_image_unit(
        &mut self,
        key: impl Into<String>,
        root: std::rc::Rc<crate::bytecode::FuncProto>,
    ) {
        self.image_units.push(crate::image::ImageUnit {
            key: key.into(),
            root,
        });
    }

    /// Serialize everything that happened after the baseline.
    ///
    /// Returns [`crate::image::ImageError::Unsupported`] when live state has
    /// no serialized form (a queued Rust job, a post-baseline native closure,
    /// a generator caught mid-step). That is a routine outcome, not a bug: the
    /// caller falls back to journal replay.
    pub fn snapshot_image(&self) -> Result<crate::image::VmImage, crate::image::ImageError> {
        crate::image::encode(self)
    }

    /// Rebuild post-baseline state from an image. `self` must be at the same
    /// baseline with the same units registered; both are checked.
    pub fn restore_image(
        &mut self,
        image: &crate::image::VmImage,
    ) -> Result<(), crate::image::ImageError> {
        crate::image::decode(self, image)
    }

    pub fn alloc_symbol(&mut self, description: Option<&str>) -> JsSymbol {
        let id = self.symbol_counter;
        self.symbol_counter += 1;
        JsSymbol(Rc::new(SymbolData {
            description: description.map(Rc::from),
            id,
        }))
    }

    // ---------------------------------------------------------------------
    // Object construction helpers
    // ---------------------------------------------------------------------

    pub fn new_object(&self) -> JsObject {
        self.alloc_ordinary(Some(self.realm.object_proto))
    }

    /// Instantiate an object-literal TEMPLATE (see [`crate::bytecode::Op::NewObjectTpl`]):
    /// clone the pre-built property map (bucket layout included — no hashing,
    /// no growth) and overwrite slots `0..N` with the evaluated values in
    /// source order. Identical to `new_object()` + N× CreateDataProperty on
    /// a fresh ordinary extensible object, where nothing user-visible can
    /// intervene or fail.
    pub fn new_object_from_tpl(
        &self,
        tpl: &crate::bytecode::ObjTemplate,
        values: impl Iterator<Item = Value>,
    ) -> JsObject {
        // Resolve (and memoize) this literal site's leaf shape in the
        // current realm: after warm-up, instantiation is one slot-vec
        // allocation + N value writes — no hashing, no per-key inserts.
        let shape = {
            let mut cache = tpl.shape_cache.borrow_mut();
            match &*cache {
                Some((root, leaf)) if Rc::ptr_eq(root, &self.realm.shape_root) => leaf.clone(),
                _ => {
                    let mut leaf = self.realm.shape_root.clone();
                    for k in tpl.map.keys() {
                        leaf = leaf.transition(k.clone());
                    }
                    *cache = Some((self.realm.shape_root.clone(), leaf.clone()));
                    leaf
                }
            }
        };
        let mut values = values;
        if tpl.map.len() == 1 {
            // A single property needs no slot buffer.
            if let Some(value) = values.next() {
                return self.alloc(ObjectData::new_shaped_one(
                    Some(self.realm.object_proto),
                    shape,
                    PropertyKind::Data { value },
                    tpl.has_idx_keys,
                ));
            }
        }
        let mut slots = crate::value::spare_slots(tpl.map.len());
        slots.extend(values.map(|value| PropertyKind::Data { value }));
        debug_assert_eq!(slots.len(), tpl.map.len(), "template arity");
        self.alloc(ObjectData::new_shaped_with(
            Some(self.realm.object_proto),
            shape,
            slots,
            tpl.has_idx_keys,
        ))
    }

    pub fn new_object_proto(&self, proto: Option<JsObject>) -> JsObject {
        self.alloc_ordinary(proto)
    }

    pub fn new_array(&self, elements: Vec<Value>) -> JsObject {
        self.alloc(ObjectData::new(
            Some(self.realm.array_proto),
            Internal::Array(elements),
        ))
    }

    /// `ArrayCreate(len)`: an array of `len` HOLES. Past the dense-storage
    /// ceiling the holes are not materialized — the array records `length`
    /// alone and its (entirely absent) elements form the sparse tail.
    pub fn new_array_of_length(&self, len: u32) -> JsObject {
        if len as usize <= crate::value::MAX_DENSE_ARRAY {
            return self.new_array(vec![Value::Hole; len as usize]);
        }
        let o = self.new_array(Vec::new());
        o.borrow_mut().array_set_length(len, true);
        o
    }

    pub fn new_string_object(&self, s: JsString) -> JsObject {
        let len = s.len_utf16();
        let o = self.alloc(ObjectData::new(
            Some(self.realm.string_proto),
            Internal::StringObj(s),
        ));
        o.borrow_mut().own_insert(
            PropertyKey::str("length"),
            Property {
                kind: PropertyKind::Data {
                    value: Value::Number(len as f64),
                },
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        o
    }

    /// Build a native function object.
    pub fn new_native(
        &self,
        name: &str,
        length: u32,
        func: impl Fn(&mut Vm, Value, &[Value]) -> Result<Value, Value>
            + std::panic::UnwindSafe
            + 'static,
    ) -> JsObject {
        let nf = NativeFunction {
            name: Rc::from(name),
            length,
            func: Rc::new(func),
            construct: None,
            kind: crate::value::NativeKind::Other,
        };
        let obj = self.alloc(ObjectData::new(
            Some(self.realm.function_proto),
            Internal::Function(FunctionInner::Native(Box::new(nf))),
        ));
        {
            let mut b = obj.borrow_mut();
            b.own_insert(
                PropertyKey::str("length"),
                Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(length as f64),
                    },
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
            b.own_insert(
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
        obj
    }

    /// Build a native constructor (callable + `new`-able).
    pub fn new_native_ctor(
        &self,
        name: &str,
        length: u32,
        call: impl Fn(&mut Vm, Value, &[Value]) -> Result<Value, Value>
            + std::panic::UnwindSafe
            + 'static,
        construct: impl Fn(&mut Vm, Value, &[Value]) -> Result<Value, Value>
            + std::panic::UnwindSafe
            + 'static,
    ) -> JsObject {
        let nf = NativeFunction {
            name: Rc::from(name),
            length,
            func: Rc::new(call),
            construct: Some(Rc::new(construct)),
            kind: crate::value::NativeKind::Other,
        };
        let obj = self.alloc(ObjectData::new(
            Some(self.realm.function_proto),
            Internal::Function(FunctionInner::Native(Box::new(nf))),
        ));
        {
            let mut b = obj.borrow_mut();
            b.own_insert(
                PropertyKey::str("length"),
                Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(length as f64),
                    },
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
            b.own_insert(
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
        obj
    }

    /// Wire `ctor.prototype = proto` (non-enumerable) and `proto.constructor =
    /// ctor` (non-enumerable), then bind `ctor` as a global of the given name.
    pub fn install_ctor(&self, name: &str, ctor: &JsObject, proto: &JsObject) {
        ctor.borrow_mut().own_insert(
            PropertyKey::str("prototype"),
            Property {
                kind: PropertyKind::Data {
                    value: Value::Object(*proto),
                },
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
        proto.borrow_mut().own_insert(
            PropertyKey::str("constructor"),
            Property::builtin(Value::Object(*ctor)),
        );
        self.define_value(&self.realm.global, name, Value::Object(*ctor));
    }

    /// Define a non-enumerable method on `target`.
    pub fn define_method(
        &self,
        target: &JsObject,
        name: &str,
        length: u32,
        func: impl Fn(&mut Vm, Value, &[Value]) -> Result<Value, Value>
            + std::panic::UnwindSafe
            + 'static,
    ) {
        let f = self.new_native(name, length, func);
        target
            .borrow_mut()
            .own_insert(PropertyKey::str(name), Property::builtin(Value::Object(f)));
    }

    /// Mark the native function at `target[name]` (an own data property,
    /// just defined by the realm's setup) as the builtin `kind`.
    pub(crate) fn set_native_kind(
        &self,
        target: &JsObject,
        name: &str,
        kind: crate::value::NativeKind,
    ) {
        let f = target
            .borrow()
            .own_get(&crate::value::StrKeyRef(name))
            .and_then(|p| p.value().cloned());
        if let Some(Value::Object(f)) = f {
            if let Internal::Function(FunctionInner::Native(nf)) = &mut f.borrow_mut().internal {
                nf.kind = kind;
            }
        }
    }

    pub fn define_value(&self, target: &JsObject, name: &str, value: Value) {
        target
            .borrow_mut()
            .own_insert(PropertyKey::str(name), Property::builtin(value));
    }

    /// Define a frozen constant (non-writable, non-enumerable, non-configurable).
    pub fn define_constant(&self, target: &JsObject, name: &str, value: Value) {
        target
            .borrow_mut()
            .own_insert(PropertyKey::str(name), Property::frozen(value));
    }

    pub fn define_value_sym(&self, target: &JsObject, key: JsSymbol, value: Value) {
        target
            .borrow_mut()
            .own_insert(PropertyKey::Sym(key), Property::builtin(value));
    }

    // ---------------------------------------------------------------------
    // Error helpers
    // ---------------------------------------------------------------------

    pub fn make_error(&self, kind: ErrorKind, message: &str) -> Value {
        let proto = match kind {
            ErrorKind::Error => &self.realm.error_proto,
            ErrorKind::Type => &self.realm.type_error_proto,
            ErrorKind::Range => &self.realm.range_error_proto,
            ErrorKind::Reference => &self.realm.reference_error_proto,
            ErrorKind::Syntax => &self.realm.syntax_error_proto,
            ErrorKind::Uri => &self.realm.uri_error_proto,
        };
        let obj = self.alloc(ObjectData::new(Some(*proto), Internal::Error));
        obj.borrow_mut().own_insert(
            PropertyKey::str("message"),
            Property::builtin(Value::str(message)),
        );
        obj.borrow_mut().own_insert(
            PropertyKey::str("stack"),
            Property::builtin(Value::str(format!("{}: {}", kind.name(), message))),
        );
        Value::Object(obj)
    }

    /// Append `proto`'s activation to the `.stack` of a propagating exception.
    /// Called by `run_frame` as a throw unwinds out of a frame, so an uncaught
    /// error accumulates one `    at name (line:col)` line per JS frame it
    /// crossed, innermost first — a stack trace built entirely on the unwind
    /// path (the happy path pays nothing). `pos` is the source offset the
    /// throw left the frame at (see [`Vm::throw_pos`]): the throwing statement
    /// for the innermost frame, the active call site for outer frames. When
    /// it is absent or the proto carries no source, the function's
    /// *definition* site is the fallback. Only `Error` objects whose `stack`
    /// is still a plain string are annotated, and frames stop accumulating
    /// once the trace is `MAX_UNWIND_FRAMES` deep (a rethrow loop must not
    /// grow the string unboundedly).
    pub(crate) fn record_unwind_frame(
        &self,
        err: &Value,
        proto: &std::rc::Rc<crate::bytecode::FuncProto>,
        pos: Option<u32>,
    ) {
        const MAX_UNWIND_FRAMES: usize = 32;
        let Value::Object(o) = err else { return };
        let mut b = o.borrow_mut();
        if !matches!(b.internal, Internal::Error) {
            return;
        }
        // `Error.captureStackTrace(err, fn)` asked for every frame at or inside
        // `fn` to be hidden. Frames arrive innermost-first on the unwind path,
        // so "hidden" is simply "record nothing until we leave `fn` itself" —
        // the marker is consumed by `fn`'s own activation and outer frames are
        // recorded normally.
        let marker_key = PropertyKey::Sym(self.realm.symbol_stack_start.clone());
        let marker = b.own_get(&marker_key).and_then(|p| p.value().cloned());
        if let Some(marker) = marker {
            let reached = match &marker {
                Value::Object(f) => match &f.borrow().internal {
                    Internal::Function(crate::value::FunctionInner::Bytecode(bf)) => {
                        std::rc::Rc::ptr_eq(&bf.proto, proto)
                    }
                    // A native `stackStartFn` never appears as a bytecode frame;
                    // treat the marker as satisfied rather than swallowing the
                    // whole trace.
                    _ => true,
                },
                _ => true,
            };
            if reached {
                b.own_remove(&marker_key);
            }
            return;
        }
        let Some(prop) = b.own_get_mut(&crate::value::StrKeyRef("stack")) else {
            return;
        };
        let PropertyKind::Data { value, .. } = prop.kind else {
            return;
        };
        let Value::String(s) = &*value else { return };
        let cur = s.as_str();
        if cur.matches("\n    at ").count() >= MAX_UNWIND_FRAMES {
            return;
        }
        let name: &str = if proto.name.is_empty() {
            "<anonymous>"
        } else {
            &proto.name
        };
        let (line, col) = match (pos, &proto.source_info) {
            (Some(off), Some(si)) => si.line_col_of(off),
            _ => (proto.source_line, proto.source_col),
        };
        let mut out = String::with_capacity(cur.len() + name.len() + 24);
        out.push_str(cur);
        out.push_str("\n    at ");
        out.push_str(name);
        if line > 0 {
            use std::fmt::Write;
            match &proto.source_label {
                Some(label) => {
                    let _ = write!(out, " ({label}:{line}:{col})");
                }
                None => {
                    let _ = write!(out, " ({line}:{col})");
                }
            }
        }
        *value = Value::str(out);
    }

    /// The deterministic clock (see `clock_ms`): every read ticks 1ms forward.
    pub fn now_ms(&mut self) -> f64 {
        self.clock_ms += 1.0;
        self.clock_ms
    }

    pub fn throw_type(&self, msg: &str) -> Value {
        self.make_error(ErrorKind::Type, msg)
    }
    pub fn throw_range(&self, msg: &str) -> Value {
        self.make_error(ErrorKind::Range, msg)
    }
    pub fn throw_reference(&self, msg: &str) -> Value {
        self.make_error(ErrorKind::Reference, msg)
    }
    pub fn throw_syntax(&self, msg: &str) -> Value {
        self.make_error(ErrorKind::Syntax, msg)
    }
    /// A catchable Error for "an execution tier reached a state it promised
    /// was impossible" (an op the dispatcher doesn't handle, a kernel slot
    /// that violates its build-time invariant, …). These used to be
    /// `unreachable!` — a process abort with no recourse for the host. A bug
    /// in a tier must stay inside the sandbox: throw a loud, catchable,
    /// reportable error instead of taking the embedder down.
    pub fn throw_internal(&self, msg: &str) -> Value {
        self.make_error(ErrorKind::Error, &format!("internal engine error: {msg}"))
    }

    // ---------------------------------------------------------------------
    // Conversions (abstract operations)
    // ---------------------------------------------------------------------

    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn to_boolean(&self, v: &Value) -> bool {
        v.truthy()
    }

    /// ToPrimitive with a hint. May call user code (Symbol.toPrimitive / valueOf
    /// / toString).
    pub fn to_primitive(&mut self, v: &Value, hint: Hint) -> Result<Value, Value> {
        let obj = match v {
            Value::Object(o) => *o,
            _ => return Ok(v.clone()),
        };
        // Symbol.toPrimitive
        let to_prim_sym = self.realm.symbol_to_primitive.clone();
        let exotic = self.get_prop(&Value::Object(obj), &PropertyKey::Sym(to_prim_sym))?;
        if !exotic.is_nullish() {
            let hint_str = match hint {
                Hint::Number => "number",
                Hint::String => "string",
                Hint::Default => "default",
            };
            let res = self.call(exotic, v.clone(), &[Value::str(hint_str)])?;
            if let Value::Object(_) = res {
                return Err(self.throw_type("Cannot convert object to primitive value"));
            }
            return Ok(res);
        }
        let order: [PropertyKey; 2] = match hint {
            Hint::String => [crate::names::key_to_string(), crate::names::key_value_of()],
            _ => [crate::names::key_value_of(), crate::names::key_to_string()],
        };
        for name in &order {
            let method = self.get_prop(&Value::Object(obj), name)?;
            if self.is_callable(&method) {
                let res = self.call(method, Value::Object(obj), &[])?;
                if !matches!(res, Value::Object(_)) {
                    return Ok(res);
                }
            }
        }
        Err(self.throw_type("Cannot convert object to primitive value"))
    }

    pub fn to_number(&mut self, v: &Value) -> Result<f64, Value> {
        Ok(match v {
            Value::Undefined | Value::Uninitialized | Value::Hole => f64::NAN,
            Value::Null => 0.0,
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Value::Number(n) => *n,
            Value::String(s) => string_to_number(s.as_str()),
            Value::Symbol(_) => return Err(self.throw_type("Cannot convert a Symbol to a number")),
            Value::BigInt(_) => {
                return Err(self.throw_type("Cannot convert a BigInt value to a number"))
            }
            Value::Object(_) => {
                let prim = self.to_primitive(v, Hint::Number)?;
                self.to_number(&prim)?
            }
        })
    }

    pub fn to_int32(&mut self, v: &Value) -> Result<i32, Value> {
        let n = self.to_number(v)?;
        Ok(to_int32(n))
    }
    pub fn to_uint32(&mut self, v: &Value) -> Result<u32, Value> {
        let n = self.to_number(v)?;
        Ok(to_uint32(n))
    }

    /// ToString. May call user code via ToPrimitive(string).
    pub fn to_js_string(&mut self, v: &Value) -> Result<JsString, Value> {
        Ok(match v {
            Value::Undefined | Value::Uninitialized | Value::Hole => JsString::new("undefined"),
            Value::Null => JsString::new("null"),
            Value::Bool(b) => JsString::new(if *b { "true" } else { "false" }),
            Value::Number(n) => JsString::new(number_to_string(*n)),
            Value::String(s) => s.clone(),
            Value::Symbol(_) => return Err(self.throw_type("Cannot convert a Symbol to a string")),
            Value::BigInt(n) => JsString::new(n.to_string()),
            Value::Object(_) => {
                let prim = self.to_primitive(v, Hint::String)?;
                self.to_js_string(&prim)?
            }
        })
    }

    pub fn to_string_lossy(&mut self, v: &Value) -> String {
        self.to_js_string(v)
            .map(|s| s.as_str().to_string())
            .unwrap_or_else(|_| "<error>".to_string())
    }

    /// `RequireObjectCoercible(v)`: a nullish base throws TypeError before any
    /// further coercion (notably before ToPropertyKey of a computed key, whose
    /// `toString` side effects must not run). `action` reads like
    /// "read properties of" in the message.
    pub fn require_object_coercible(&mut self, v: &Value, action: &str) -> Result<(), Value> {
        match v {
            Value::Undefined => Err(self.throw_type(&format!("Cannot {action} undefined"))),
            Value::Null => Err(self.throw_type(&format!("Cannot {action} null"))),
            _ => Ok(()),
        }
    }

    pub fn to_property_key(&mut self, v: &Value) -> Result<PropertyKey, Value> {
        match v {
            Value::Symbol(s) => Ok(PropertyKey::Sym(s.clone())),
            Value::String(s) => Ok(PropertyKey::Str(s.clone())),
            _ => {
                let prim = self.to_primitive(v, Hint::String)?;
                if let Value::Symbol(s) = prim {
                    Ok(PropertyKey::Sym(s))
                } else {
                    Ok(PropertyKey::Str(self.to_js_string(&prim)?))
                }
            }
        }
    }

    /// ToObject — wraps primitives.
    pub fn to_object(&mut self, v: &Value) -> Result<JsObject, Value> {
        match v {
            Value::Object(o) => Ok(*o),
            Value::String(s) => Ok(self.new_string_object(s.clone())),
            Value::Number(n) => Ok(self.alloc(ObjectData::new(
                Some(self.realm.number_proto),
                Internal::Number(*n),
            ))),
            Value::Bool(b) => Ok(self.alloc(ObjectData::new(
                Some(self.realm.boolean_proto),
                Internal::Boolean(*b),
            ))),
            Value::Symbol(s) => Ok(self.alloc(ObjectData::new(
                Some(self.realm.symbol_proto),
                Internal::Symbol(s.clone()),
            ))),
            Value::BigInt(n) => Ok(self.alloc(ObjectData::new(
                Some(self.realm.bigint_proto),
                Internal::BigIntObj(n.clone()),
            ))),
            Value::Undefined | Value::Uninitialized | Value::Hole | Value::Null => {
                Err(self.throw_type("Cannot convert undefined or null to object"))
            }
        }
    }

    /// Consume one unit of the opcode budget from a native builtin loop. The
    /// spec mandates O(len) walks for the generic Array methods, and `len` can
    /// be up to 2^53-1 on an array-like — without metering, a hostile
    /// `{length: 2**53}` receiver would hang the engine where a JS `while`
    /// loop could not. Same semantics as the interpreter loop: budget
    /// exhaustion and observed interrupts throw uncatchably (the budget is
    /// zeroed so `try/catch` cannot resume).
    pub fn native_tick(&mut self) -> Result<(), Value> {
        if let Some(budget) = self.op_budget.as_mut() {
            if *budget == 0 {
                return Err(self.throw_range("execution budget exceeded"));
            }
            *budget -= 1;
        }
        if self.interrupt.is_some() {
            self.native_poll = self.native_poll.wrapping_add(1);
            if self.native_poll & 0xFF == 0 {
                if let Some(flag) = &self.interrupt {
                    if flag.load(std::sync::atomic::Ordering::Relaxed) {
                        self.op_budget = Some(0);
                        return Err(self.throw_range("execution interrupted"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn to_length(&mut self, v: &Value) -> Result<usize, Value> {
        let n = self.to_number(v)?;
        if n.is_nan() || n <= 0.0 {
            return Ok(0);
        }
        let n = n.floor();
        Ok(n.min(9007199254740991.0) as usize)
    }

    // ---------------------------------------------------------------------
    // Property access
    // ---------------------------------------------------------------------

    pub fn is_callable(&self, v: &Value) -> bool {
        // A proxy carries its callability flag (captured at creation), so
        // `ObjectData::is_callable` already answers correctly for proxies,
        // including revoked function proxies.
        matches!(v, Value::Object(o) if o.borrow().is_callable())
    }

    /// IsConstructor: the value is a function with a `[[Construct]]` — a native
    /// constructor, an ordinary (non-arrow/method/generator/async) bytecode
    /// function, or a bound function whose target is a constructor.
    pub fn is_constructor(&self, v: &Value) -> bool {
        let o = match v {
            Value::Object(o) => o,
            _ => return false,
        };
        // Resolve to a verdict (or, for bound functions, the target to recurse on)
        // without holding the borrow across the recursive call.
        enum Verdict {
            Is(bool),
            Bound(JsObject),
        }
        let verdict = {
            let b = o.borrow();
            match b.as_function() {
                Some(FunctionInner::Native(nf)) => Verdict::Is(nf.construct.is_some()),
                Some(FunctionInner::Bytecode(bf)) => {
                    let k = bf.proto.kind;
                    Verdict::Is(
                        !(k.is_async() || k.is_generator() || k.is_arrow() || k.is_method()),
                    )
                }
                Some(FunctionInner::Bound(bound)) => Verdict::Bound(bound.target),
                None => match &b.internal {
                    // A Proxy is a constructor iff its target is.
                    Internal::Proxy(p) if !p.revoked => Verdict::Bound(p.target),
                    _ => return false,
                },
            }
        };
        match verdict {
            Verdict::Is(b) => b,
            Verdict::Bound(target) => self.is_constructor(&Value::Object(target)),
        }
    }

    /// Ordinary [[Get]] following the prototype chain, honoring accessors and
    /// array exotic behavior.
    /// `Get(O, ToString(idx))` specialized for integer keys — the element
    /// read every array builtin and iterator step performs. Reads a dense
    /// element directly when nothing can shadow it (no reified props),
    /// skipping the idx→String key allocation and property-map machinery;
    /// every other case takes the exact spec path.
    pub fn get_index(&mut self, base: &Value, idx: u32) -> Result<Value, Value> {
        if let Value::Object(o) = base {
            let b = o.borrow();
            if let Internal::Array(arr) = &b.internal {
                if b.own_is_empty() {
                    if let Some(v) = arr.get(idx as usize) {
                        if !matches!(v, Value::Hole) {
                            return Ok(v.clone());
                        }
                    }
                }
            }
        }
        self.get_prop(base, &PropertyKey::from_index(idx))
    }

    pub fn get_prop(&mut self, base: &Value, key: &PropertyKey) -> Result<Value, Value> {
        // Fast paths for primitives without boxing.
        match base {
            Value::Undefined | Value::Uninitialized | Value::Hole | Value::Null => Err(self
                .throw_type(&format!(
                    "Cannot read properties of {} (reading '{}')",
                    if base.is_null() { "null" } else { "undefined" },
                    key_display(key)
                ))),
            Value::String(s) => {
                if let Some(v) = self.string_own_prop(s, key) {
                    return Ok(v);
                }
                // fall through to String.prototype
                let proto = self.realm.string_proto;
                self.get_from_object(&proto, key, base.clone())
            }
            Value::Number(_) => {
                let proto = self.realm.number_proto;
                self.get_from_object(&proto, key, base.clone())
            }
            Value::Bool(_) => {
                let proto = self.realm.boolean_proto;
                self.get_from_object(&proto, key, base.clone())
            }
            Value::Symbol(_) => {
                let proto = self.realm.symbol_proto;
                self.get_from_object(&proto, key, base.clone())
            }
            Value::BigInt(_) => {
                let proto = self.realm.bigint_proto;
                self.get_from_object(&proto, key, base.clone())
            }
            Value::Object(o) => self.get_from_object(o, key, base.clone()),
        }
    }

    fn string_own_prop(&self, s: &JsString, key: &PropertyKey) -> Option<Value> {
        if key.is_str("length") {
            return Some(Value::Number(s.len_utf16() as f64));
        }
        if let Some(idx) = key.array_index() {
            if let Some(u) = s.code_unit_at(idx as usize) {
                return Some(Value::String(JsString::from_code_units(&[u])));
            }
        }
        None
    }

    pub(crate) fn get_from_object(
        &mut self,
        start: &JsObject,
        key: &PropertyKey,
        receiver: Value,
    ) -> Result<Value, Value> {
        // TypedArray exotic: integer indices read elements and never fall
        // through to the prototype (CanonicalNumericIndexString).
        {
            let is_ta = matches!(start.borrow().internal, Internal::TypedArray(_));
            if is_ta {
                if let Some(idx) = key.array_index() {
                    return Ok(self.ta_get(start, idx as usize));
                }
                if let Some(s) = key.as_str() {
                    if s != "length" && crate::vm::is_canonical_numeric(s) {
                        return Ok(Value::Undefined);
                    }
                }
            }
        }
        // Walk the prototype chain. Each level is resolved under a SINGLE
        // `RefCell` borrow that decides the outcome, then releases the borrow
        // before any re-entrant call (getter / proxy trap). The decision is
        // captured in `Step` so the borrow never spans `self.call`/`proxy_get`.
        enum Step {
            /// A resolved value (data property, array/string element, namespace
            /// export, or a missing namespace key → `undefined`).
            Value(Value),
            /// An accessor — call this getter with `receiver`.
            Getter(Value),
            /// This level is a Proxy — dispatch its `[[Get]]` trap.
            Proxy,
            /// A namespace binding read in the Temporal Dead Zone.
            NsUninitialized,
            /// Not an own property here — continue to this `[[Prototype]]`
            /// (`None` ends the chain with `undefined`).
            Climb(Option<JsObject>),
            /// A pending function `prototype` at this level: make it and
            /// look again.
            Lazy,
        }
        // Ordinary own-property resolution shared by every (non-exotic) level.
        // A reified `props` entry shadows any dense array/string element.
        let ordinary = |b: &ObjectData| -> Step {
            match b.own_get(key) {
                Some(prop) => match &prop.kind {
                    PropertyKind::Data { value, .. } => {
                        if crate::value::is_pending_prototype(value) {
                            Step::Lazy
                        } else {
                            Step::Value(value.clone())
                        }
                    }
                    PropertyKind::Accessor(acc) => match acc.get {
                        Some(g) => Step::Getter(Value::Object(g)),
                        None => Step::Value(Value::Undefined),
                    },
                },
                None => Step::Climb(b.proto),
            }
        };
        let mut cur = *start;
        loop {
            let step = {
                let b = cur.borrow();
                match &b.internal {
                    // Proxy [[Get]] (base or encountered up the chain): trap.
                    Internal::Proxy(_) => Step::Proxy,
                    // Module Namespace [[Get]]: a string key reads the live
                    // export binding (uninitialized → ReferenceError; unknown →
                    // undefined, the namespace proto is null); symbols
                    // (@@toStringTag) fall through to ordinary props.
                    Internal::ModuleNamespace(ns) => match key {
                        PropertyKey::Str(s) => match ns.exports.get(s) {
                            Some(cell) => {
                                let v = cell.borrow().clone();
                                if matches!(v, Value::Uninitialized) {
                                    Step::NsUninitialized
                                } else {
                                    Step::Value(v)
                                }
                            }
                            None => Step::Value(Value::Undefined),
                        },
                        PropertyKey::Sym(_) => ordinary(&b),
                    },
                    // Mapped arguments: an aliased index reads the live
                    // parameter CELL, not the stale `props` value.
                    Internal::Arguments(map) => {
                        let aliased = key.array_index().and_then(|idx| {
                            if b.own_contains_key(key) {
                                map.get(idx as usize).and_then(|c| c.clone())
                            } else {
                                None
                            }
                        });
                        match aliased {
                            Some(cell) => Step::Value(cell.borrow().clone()),
                            None => ordinary(&b),
                        }
                    }
                    // Array exotic: `length` and dense indices. A reified
                    // `props` entry for the key shadows the dense Vec; a hole is
                    // an absent index (climb the chain → undefined).
                    Internal::Array(arr) => {
                        if key.is_str("length") {
                            if b.own_contains_key(key) {
                                ordinary(&b)
                            } else {
                                Step::Value(Value::Number(arr.len() as f64))
                            }
                        } else if let Some(idx) = key.array_index() {
                            if b.own_contains_key(key) {
                                ordinary(&b)
                            } else {
                                match arr.get(idx as usize) {
                                    Some(v) if !matches!(v, Value::Hole) => Step::Value(v.clone()),
                                    _ => ordinary(&b),
                                }
                            }
                        } else {
                            ordinary(&b)
                        }
                    }
                    Internal::StringObj(s) => match self.string_own_prop(s, key) {
                        Some(v) => Step::Value(v),
                        None => ordinary(&b),
                    },
                    _ => ordinary(&b),
                }
            };
            match step {
                Step::Value(v) => return Ok(v),
                Step::Getter(g) => return self.call(g, receiver, &[]),
                Step::Proxy => return self.proxy_get(&cur, key, receiver),
                Step::NsUninitialized => {
                    return Err(self.throw_reference("Cannot access binding before initialization"))
                }
                Step::Climb(Some(p)) => cur = p,
                Step::Climb(None) => return Ok(Value::Undefined),
                Step::Lazy => self.materialize_prototype(&cur),
            }
        }
    }

    /// Ordinary [[Set]].
    /// `[[Set]]` with sloppy-mode semantics: a failed write (non-writable,
    /// setter-less accessor, primitive base, non-extensible add) silently no-ops.
    pub fn set_prop(&mut self, base: &Value, key: &PropertyKey, value: Value) -> Result<(), Value> {
        self.set_prop_mode(base, key, value, false).map(|_| ())
    }

    /// `PutValue` with Throw=true (strict-mode assignment): the same failures
    /// throw a `TypeError` instead of silently no-op'ing.
    pub fn set_prop_strict(
        &mut self,
        base: &Value,
        key: &PropertyKey,
        value: Value,
    ) -> Result<(), Value> {
        self.set_prop_mode(base, key, value, true).map(|_| ())
    }

    /// `[[Set]]` reporting its boolean result instead of throwing or silently
    /// no-op'ing (`Reflect.set`, whose caller decides what a `false` means).
    pub fn set_prop_report(
        &mut self,
        base: &Value,
        key: &PropertyKey,
        value: Value,
    ) -> Result<bool, Value> {
        self.set_prop_mode(base, key, value, false)
    }

    /// `[[Set]]`. Returns whether the write succeeded; when `strict`, a failure
    /// is raised as a `TypeError` instead of being reported.
    fn set_prop_mode(
        &mut self,
        base: &Value,
        key: &PropertyKey,
        value: Value,
        strict: bool,
    ) -> Result<bool, Value> {
        let obj = match base {
            Value::Object(o) => *o,
            Value::Undefined | Value::Null => {
                return Err(self.throw_type(&format!(
                    "Cannot set properties of {} (setting '{}')",
                    if base.is_null() { "null" } else { "undefined" },
                    key_display(key)
                )))
            }
            // Setting a property on a primitive: the [[Set]] walk runs over
            // ToObject(base)'s prototype chain — an inherited setter (or
            // proxy trap) observes the PRIMITIVE receiver — and only the
            // final create-own-property step fails (strict TypeError, sloppy
            // no-op), handled after the loop.
            _ => self.to_object(base)?,
        };
        let primitive_receiver = !matches!(base, Value::Object(_));
        // TypedArray exotic: integer-index writes coerce per the element kind
        // (ToBigInt for BigInt arrays, ToNumber otherwise) and store the element
        // (out-of-range and non-index numeric keys are ignored after coercion).
        {
            let ta_kind = match &obj.borrow().internal {
                Internal::TypedArray(t) => Some(t.kind),
                _ => None,
            };
            if let Some(kind) = ta_kind {
                if let Some(idx) = key.array_index() {
                    self.ta_write(&obj, idx as usize, &value)?;
                    return Ok(true);
                }
                if let Some(s) = key.as_str() {
                    if s != "length" && crate::vm::is_canonical_numeric(s) {
                        // numeric non-index key on a typed array: coerce (which may
                        // throw) then no-op.
                        if kind.is_bigint() {
                            let _ = self.to_bigint(&value)?;
                        } else {
                            let _ = self.to_number(&value)?;
                        }
                        return Ok(true);
                    }
                }
            }
        }
        // String exotic [[Set]]: an in-range integer index names a
        // non-writable own data property (the character), so a write fails —
        // strict throws, sloppy is a silent no-op. (Out-of-range indices and
        // other keys fall through to ordinary behavior.)
        {
            let blocked = if let Internal::StringObj(s) = &obj.borrow().internal {
                key.array_index()
                    .is_some_and(|i| (i as usize) < s.len_utf16())
            } else {
                false
            };
            if blocked {
                if strict {
                    return Err(self.throw_type(&format!(
                        "Cannot assign to read only property '{}' of a String",
                        key_display(key)
                    )));
                }
                return Ok(false);
            }
        }
        // Walk proto chain to find a setter / writable check.
        let mut cur = obj;
        loop {
            // Proxy exotic [[Set]]: dispatch the trap (base or inherited proxy).
            // A strict assignment throws when [[Set]] reports failure (PutValue).
            if matches!(cur.borrow().internal, Internal::Proxy(_)) {
                let ok = self.proxy_set(&cur, key, value, base.clone())?;
                if !ok && strict {
                    return Err(self.throw_type(&format!(
                        "Cannot assign to read only property '{}'",
                        key_display(key)
                    )));
                }
                return Ok(ok);
            }
            // Module Namespace exotic [[Set]]: always returns false (a strict
            // write throws, sloppy is a silent no-op), for any key.
            if matches!(cur.borrow().internal, Internal::ModuleNamespace(_)) {
                if strict {
                    return Err(self.throw_type(&format!(
                        "Cannot assign to read only property '{}' of a module namespace object",
                        key_display(key)
                    )));
                }
                return Ok(false);
            }
            // TypedArray exotic [[Set]] reached via the proto chain (receiver is
            // an ordinary object): a canonical numeric key that is NOT a valid
            // index is absorbed (returns true, no receiver property created); a
            // valid index behaves like an inherited writable data property
            // (shadows on the receiver).
            if !cur.same(&obj) && matches!(cur.borrow().internal, Internal::TypedArray(_)) {
                let n: Option<f64> = if let Some(i) = key.array_index() {
                    Some(i as f64)
                } else {
                    key.as_str().and_then(|s| {
                        if is_canonical_numeric(s) {
                            Some(s.parse::<f64>().unwrap_or(f64::NAN))
                        } else {
                            None
                        }
                    })
                };
                if let Some(n) = n {
                    if self.ta_valid_index(&cur, n) {
                        break;
                    }
                    return Ok(true);
                }
            }
            let accessor = {
                let b = cur.borrow();
                match b.own_get(key) {
                    Some(PropRef {
                        kind: PropertyKind::Accessor(acc),
                        ..
                    }) => Some(acc.set.map(Value::Object)),
                    // (A pending function `prototype` is a data property
                    // like any other here: only its attributes matter. An
                    // own write replaces it unseen; an inherited one is
                    // shadowed or refused.)
                    Some(PropRef {
                        kind: PropertyKind::Data { .. },
                        writable,
                        ..
                    }) => {
                        if cur.same(&obj) {
                            // own data property: overwrite if writable
                            if writable {
                                None // handled below by direct set
                            } else if strict {
                                return Err(self.throw_type(&format!(
                                    "Cannot assign to read only property '{}' of object",
                                    key_display(key)
                                )));
                            } else {
                                return Ok(false); // non-writable: ignore (non-strict)
                            }
                        } else {
                            // inherited data property: shadow on receiver if writable
                            if writable {
                                break;
                            } else if strict {
                                return Err(self.throw_type(&format!(
                                    "Cannot assign to read only property '{}' of object",
                                    key_display(key)
                                )));
                            } else {
                                return Ok(false);
                            }
                        }
                    }
                    None => {
                        // Array exotic own data slots live in `internal`, not
                        // `props`: the virtual `length` and any live (non-hole)
                        // dense element are own writable data properties, so
                        // the write must not consult the prototype chain
                        // (which could hold a proxy trap or a read-only index
                        // that would wrongly veto the assignment). A hole IS
                        // absent, so it still walks the chain like the spec's
                        // ordinary [[Set]].
                        let dense_own = match &b.internal {
                            Internal::Array(arr) => match key.as_str() {
                                Some("length") => true,
                                _ => key.array_index().is_some_and(|i| {
                                    (i as usize) < arr.len()
                                        && !matches!(arr[i as usize], Value::Hole)
                                }),
                            },
                            _ => false,
                        };
                        if dense_own {
                            break;
                        }
                        let proto = b.proto;
                        drop(b);
                        match proto {
                            Some(p) => {
                                cur = p;
                                continue;
                            }
                            None => break,
                        }
                    }
                }
            };
            match accessor {
                Some(Some(setter)) => {
                    self.call(setter, base.clone(), &[value])?;
                    return Ok(true);
                }
                Some(None) => {
                    // accessor with no setter: throws in strict, ignored otherwise
                    if strict {
                        return Err(self.throw_type(&format!(
                            "Cannot set property '{}' of object which has only a getter",
                            key_display(key)
                        )));
                    }
                    return Ok(false);
                }
                None => break, // own writable data property
            }
        }
        // A primitive receiver cannot take an own property (spec
        // OrdinarySetWithOwnDescriptor step 3.b): strict throws, sloppy no-ops.
        if primitive_receiver {
            if strict {
                let ts = self.to_string_lossy(base);
                return Err(self.throw_type(&format!(
                    "Cannot create property '{}' on {} '{}'",
                    key_display(key),
                    base.type_of(),
                    ts
                )));
            }
            return Ok(false);
        }
        // Define / update own data property on the receiver object.
        self.ordinary_define_own(&obj, key, value, strict)
    }

    fn ordinary_define_own(
        &mut self,
        obj: &JsObject,
        key: &PropertyKey,
        value: Value,
        strict: bool,
    ) -> Result<bool, Value> {
        // Array `length` is never a plain data slot: an assignment to it runs
        // the full `ArraySetLength` (ToUint32 + ToNumber coercions, the
        // element-deleting truncation, the writable check that a coercion side
        // effect may itself have installed). Route it through the array exotic
        // [[DefineOwnProperty]] rather than the ordinary props path below.
        if key.is_str("length") && obj.borrow().is_array() {
            // Fast path for the overwhelmingly common `arr.length = <number>`:
            // an empty `props` means `length` is derived (so writable) and no
            // index is reified (so none can be non-configurable and block the
            // truncation), and a Number needs no observable coercion — the
            // whole of ArraySetLength collapses to the storage update.
            if let Value::Number(n) = &value {
                let n = *n;
                let mut b = obj.borrow_mut();
                if b.own_is_empty() {
                    let len = n as u32;
                    if (len as f64) != n || n < 0.0 {
                        drop(b);
                        return Err(self.throw_range("Invalid array length"));
                    }
                    b.array_set_length(len, true);
                    return Ok(true);
                }
            }
            let desc = crate::builtins::fundamental::PropDesc::value_only(value);
            let ok =
                crate::builtins::fundamental::define_own_property(self, obj, key, &desc, false)?;
            if !ok && strict {
                return Err(
                    self.throw_type("Cannot assign to read only property 'length' of object")
                );
            }
            return Ok(ok);
        }
        let mut b = obj.borrow_mut();
        // Mapped arguments: a [[Set]] on an aliased index writes the parameter
        // CELL too (the ordinary props entry below stays in sync).
        if let Internal::Arguments(map) = &b.internal {
            if let Some(idx) = key.array_index() {
                if b.own_contains_key(key) {
                    if let Some(Some(cell)) = map.get(idx as usize) {
                        *cell.borrow_mut() = value.clone();
                    }
                }
            }
        }
        // Array exotic write. A reified `props` entry for an index/length shadows
        // the dense store, so route the write through the ordinary props path
        // below (which honours its writable flag) when such an entry exists.
        // Both lookups below matter to an array receiver only (they guard
        // the dense-element branch), so any other object skips them.
        let is_array = b.is_array();
        let has_props_entry = is_array && b.own_contains_key(key);
        let extensible = b.extensible;
        // A non-writable `length` marker blocks index writes past the end.
        let len_not_writable = is_array
            && matches!(
                b.own_get(&PropertyKey::str("length")),
                Some(PropRef {
                    kind: PropertyKind::Data { .. },
                    writable: false,
                    ..
                })
            );
        let array_length = if is_array { b.array_length() } else { 0 };
        if !has_props_entry {
            if let Some(index) = key.array_index().filter(|_| b.is_array()) {
                let idx = index as usize;
                let dense_len = match &b.internal {
                    Internal::Array(arr) => arr.len(),
                    _ => 0,
                };
                // An append OR an in-bounds hole fill CREATES a property
                // (a hole is absent), so a non-extensible receiver rejects
                // it (OrdinarySet → CreateDataProperty → [[DefineOwnProperty]]
                // step 2.b): silently in sloppy mode, TypeError in strict.
                // Object.seal/preventExtensions on a dense array land here.
                let creates = match &b.internal {
                    Internal::Array(arr) => idx >= dense_len || matches!(arr[idx], Value::Hole),
                    _ => true,
                };
                if creates && !extensible {
                    if strict {
                        drop(b);
                        return Err(self.throw_type(&format!(
                            "Cannot add property {}, object is not extensible",
                            key_display(key)
                        )));
                    }
                    return Ok(false);
                }
                if index >= array_length && len_not_writable {
                    // Growing past a non-writable `length` is rejected
                    // (silently in sloppy mode, TypeError in strict).
                    if strict {
                        return Err(
                            self.throw_type("Cannot add property, array length is not writable")
                        );
                    }
                    return Ok(false);
                }
                if idx >= crate::value::MAX_DENSE_ARRAY {
                    // Past the dense-storage ceiling: the element becomes an
                    // ordinary own data property (the sparse tail) and `length`
                    // grows to cover it.
                    b.own_insert(key.clone(), Property::data(value));
                    b.array_grow_length(index.saturating_add(1));
                    return Ok(true);
                }
                if idx >= dense_len {
                    // Writing past the end leaves holes in the gap.
                    if let Internal::Array(arr) = &mut b.internal {
                        arr.resize(idx + 1, Value::Hole);
                    }
                    b.array_grow_length(index + 1);
                }
                if let Internal::Array(arr) = &mut b.internal {
                    arr[idx] = value;
                }
                return Ok(true);
            }
        }
        let mut ok = true;
        match b.own_get_mut(key) {
            Some(p) => match p.kind {
                // (A pending function `prototype` overwritten here was never
                // seen: the object it stood for is never made.)
                PropertyKind::Data { value: slot } => {
                    if p.writable {
                        *slot = value;
                    } else {
                        ok = false;
                    }
                }
                PropertyKind::Accessor(_) => {
                    // shouldn't get here (handled above), ignore
                    ok = false;
                }
            },
            None => {
                if !b.extensible {
                    if strict {
                        drop(b);
                        return Err(self.throw_type(&format!(
                            "Cannot add property {}, object is not extensible",
                            key_display(key)
                        )));
                    }
                    return Ok(false);
                }
                b.own_insert(key.clone(), Property::data(value));
                // A newly created own index property on an array grows `length`
                // to cover it (array exotic [[DefineOwnProperty]] step 3.g).
                if b.is_array() {
                    if let Some(i) = key.array_index() {
                        b.array_grow_length(i.saturating_add(1));
                    }
                }
            }
        }
        Ok(ok)
    }

    /// [[Delete]].
    pub fn delete_prop(&mut self, base: &Value, key: &PropertyKey) -> Result<bool, Value> {
        let obj = match base {
            Value::Object(o) => *o,
            _ => return Ok(true),
        };
        // TypedArray integer-indexed exotic [[Delete]]: a valid index cannot be
        // deleted (false); any other canonical numeric index deletes vacuously.
        if self.ta_kind(&obj).is_some() {
            if let Some(n) = crate::builtins::fundamental::canonical_numeric_index(key) {
                return Ok(!self.ta_valid_index(&obj, n));
            }
        }
        if matches!(obj.borrow().internal, Internal::Proxy(_)) {
            return self.proxy_delete(&obj, key);
        }
        // Module Namespace exotic [[Delete]]: an export name refuses (false);
        // any other STRING key deletes vacuously (true). Symbol keys fall
        // through to the ordinary path (@@toStringTag is non-configurable).
        if let Internal::ModuleNamespace(ns) = &obj.borrow().internal {
            if let PropertyKey::Str(s) = key {
                return Ok(!ns.exports.contains_key(s));
            }
        }
        let mut b = obj.borrow_mut();
        // A reified `props` entry for an index shadows the dense slot; honour its
        // configurable flag and fall through to the ordinary delete below.
        let own_configurable = b.own_get(key).map(|p| p.configurable);
        let has_props_entry = own_configurable.is_some();
        if !has_props_entry {
            if let Internal::Array(arr) = &mut b.internal {
                if let Some(idx) = key.array_index() {
                    let idx = idx as usize;
                    if idx < arr.len() {
                        arr[idx] = Value::Hole; // delete punches a hole
                    }
                    return Ok(true);
                }
            }
        }
        // Exotic non-configurable own slots that aren't reified in `props`:
        // an array's `length`, and a String object's `length` and in-range
        // index characters — none are deletable (delete returns false).
        if !has_props_entry {
            match &b.internal {
                Internal::Array(_) if key.is_str("length") => return Ok(false),
                Internal::StringObj(s) => {
                    if key.is_str("length") {
                        return Ok(false);
                    }
                    if let Some(i) = key.array_index() {
                        if (i as usize) < s.len_utf16() {
                            return Ok(false);
                        }
                    }
                }
                _ => {}
            }
        }
        match own_configurable {
            Some(false) => Ok(false),
            Some(true) => {
                b.own_remove(key);
                // Removing a reified array-index override exposes the stale dense
                // slot it shadowed; clear it so the deleted index reads as a hole.
                if let Internal::Array(arr) = &mut b.internal {
                    if let Some(idx) = key.array_index() {
                        let idx = idx as usize;
                        if idx < arr.len() {
                            arr[idx] = Value::Hole;
                        }
                    }
                }
                // Deleting a mapped arguments index severs the parameter alias.
                if let Internal::Arguments(map) = &mut b.internal {
                    if let Some(idx) = key.array_index() {
                        if let Some(slot) = map.get_mut(idx as usize) {
                            *slot = None;
                        }
                    }
                }
                Ok(true)
            }
            None => Ok(true),
        }
    }

    pub fn has_prop(&mut self, base: &Value, key: &PropertyKey) -> Result<bool, Value> {
        let obj = match base {
            Value::Object(o) => *o,
            _ => return Err(self.throw_type("Cannot use 'in' operator on non-object")),
        };
        // TypedArray integer-indexed exotic [[HasProperty]]: a canonical numeric
        // index is present iff it is a valid integer index (no prototype walk).
        if self.ta_kind(&obj).is_some() {
            if let Some(n) = crate::builtins::fundamental::canonical_numeric_index(key) {
                return Ok(self.ta_valid_index(&obj, n));
            }
        }
        let mut cur = obj;
        loop {
            // Proxy exotic [[HasProperty]]: dispatch the trap (base or inherited).
            if matches!(cur.borrow().internal, Internal::Proxy(_)) {
                return self.proxy_has(&cur, key);
            }
            let (has, proto) = {
                let b = cur.borrow();
                let mut has = b.own_contains_key(key);
                // Module Namespace exotic [[HasProperty]]: export names are
                // present (symbols consult the ordinary props above).
                if let Internal::ModuleNamespace(ns) = &b.internal {
                    if let PropertyKey::Str(s) = key {
                        if ns.exports.contains_key(s) {
                            has = true;
                        }
                    }
                }
                if let Internal::Array(arr) = &b.internal {
                    if key.is_str("length") {
                        has = true;
                    }
                    if let Some(idx) = key.array_index() {
                        // A hole is absent for HasProperty / `in`.
                        if let Some(v) = arr.get(idx as usize) {
                            if !matches!(v, Value::Hole) {
                                has = true;
                            }
                        }
                    }
                }
                // String exotic: `length` and in-range character indices are own
                // properties (so generic array-likes over a String wrapper see
                // them — `get_from_object` already reads them via string_own_prop).
                if let Internal::StringObj(s) = &b.internal {
                    if key.is_str("length") {
                        has = true;
                    } else if let Some(idx) = key.array_index() {
                        if (idx as usize) < s.len_utf16() {
                            has = true;
                        }
                    }
                }
                (has, b.proto)
            };
            if has {
                return Ok(true);
            }
            match proto {
                Some(p) => cur = p,
                None => return Ok(false),
            }
        }
    }

    // ---------------------------------------------------------------------
    // Own-key enumeration (spec OwnPropertyKeys ordering)
    // ---------------------------------------------------------------------

    /// Own keys in spec order: integer indices ascending, then string keys in
    /// insertion order, then symbols in insertion order.
    /// Whether `k` names an engine-internal slot stored in `props` for
    /// convenience but invisible to the language (filtered from
    /// `[[OwnPropertyKeys]]`, hence from `getOwnPropertyNames`/`-Symbols`/
    /// `Reflect.ownKeys`). These are always non-enumerable, so the enumerable-only
    /// surfaces (`Object.keys`, spread, `for-in`) already exclude them.
    fn is_internal_slot_key(&self, k: &PropertyKey) -> bool {
        match k {
            // Every slot name starts with `[`; an ordinary key is rejected
            // on that byte, before it is validated as a `&str`.
            PropertyKey::Str(s) => {
                s.wtf8_bytes().first() == Some(&b'[')
                    && matches!(
                        s.as_str(),
                        crate::typed_array::ARRAY_BUFFER_MAX_SLOT
                    // A RegExp's [[IsRegExp]]/[[Source]]/[[Flags]] slots.
                    | "[[IsRegExp]]"
                            | "[[Source]]"
                            | "[[Flags]]"
                    )
            }
            PropertyKey::Sym(sym) => {
                *sym == self.realm.symbol_array_buffer_shared
                    || *sym == self.realm.symbol_disposable_state
                    || *sym == self.realm.symbol_async_disposable_state
                    || *sym == self.realm.symbol_sync_iterator_record
                    || *sym == self.realm.symbol_intl_locale
                    || *sym == self.realm.symbol_intl_plural_rules
                    || *sym == self.realm.symbol_intl_number_format
                    || *sym == self.realm.symbol_stack_start
                    || *sym == self.realm.symbol_eval_vars
            }
        }
    }

    pub fn own_keys(&self, obj: &JsObject) -> Vec<PropertyKey> {
        let b = obj.borrow();
        let mut int_keys: Vec<u32> = Vec::new();
        let mut str_keys: Vec<PropertyKey> = Vec::new();
        let mut sym_keys: Vec<PropertyKey> = Vec::new();
        if let Internal::Array(arr) = &b.internal {
            for (i, v) in arr.iter().enumerate() {
                // Holes are absent: they contribute no own key.
                if !matches!(v, Value::Hole) {
                    int_keys.push(i as u32);
                }
            }
        }
        if let Internal::StringObj(s) = &b.internal {
            for i in 0..s.len_utf16() {
                int_keys.push(i as u32);
            }
        }
        if let Internal::TypedArray(t) = &b.internal {
            // The LIVE element count: a length-tracking view follows its
            // resizable buffer, and an out-of-bounds view has no index keys.
            let len = crate::typed_array::ta_eff_length(t);
            for i in 0..len.min(crate::value::MAX_DENSE_ARRAY) {
                int_keys.push(i as u32);
            }
        }
        // An array's (and a String object's) `length` is an own property
        // surfaced by [[OwnPropertyKeys]] right after the integer indices and
        // before the other string keys — unless it has already been reified
        // into `props` (e.g. by freeze/seal, where the props loop emits it).
        if matches!(b.internal, Internal::Array(_) | Internal::StringObj(_))
            && !b.own_contains_key(&PropertyKey::str("length"))
        {
            str_keys.push(PropertyKey::str("length"));
        }
        // Module Namespace exotic [[OwnPropertyKeys]]: the (pre-sorted) export
        // names come first, then the ordinary symbol keys (@@toStringTag).
        if let Internal::ModuleNamespace(ns) = &b.internal {
            for name in ns.exports.keys() {
                str_keys.push(PropertyKey::Str(name.clone()));
            }
        }
        for k in b.own_keys_iter() {
            // Engine-internal slots (a buffer's `[[ArrayBufferMaxByteLength]]`,
            // the SharedArrayBuffer brand) are not real properties: they never
            // surface through `[[OwnPropertyKeys]]`.
            if self.is_internal_slot_key(k) {
                continue;
            }
            match k {
                PropertyKey::Str(_) => {
                    if let Some(idx) = k.array_index() {
                        int_keys.push(idx);
                    } else {
                        str_keys.push(k.clone());
                    }
                }
                PropertyKey::Sym(_) => sym_keys.push(k.clone()),
            }
        }
        int_keys.sort_unstable();
        int_keys.dedup();
        let mut out: Vec<PropertyKey> =
            Vec::with_capacity(int_keys.len() + str_keys.len() + sym_keys.len());
        for i in int_keys {
            out.push(PropertyKey::from_index(i));
        }
        out.extend(str_keys);
        out.extend(sym_keys);
        out
    }

    /// `[[OwnPropertyKeys]]` that dispatches the Proxy `ownKeys` trap; otherwise
    /// the ordinary `own_keys`. Use this wherever the object may be a Proxy.
    pub fn own_property_keys(&mut self, obj: &JsObject) -> Result<Vec<PropertyKey>, Value> {
        if matches!(obj.borrow().internal, Internal::Proxy(_)) {
            self.proxy_own_keys(obj)
        } else {
            Ok(self.own_keys(obj))
        }
    }

    /// Enumerable own keys (string + symbol), proxy-aware: for a Proxy this uses
    /// the `ownKeys` + `getOwnPropertyDescriptor` traps; ordinary objects read
    /// their property map directly. Used by `Object.assign`, object spread, etc.
    pub fn enumerable_own_keys_dyn(&mut self, o: &JsObject) -> Result<Vec<PropertyKey>, Value> {
        self.enumerable_own_keys_excluding(o, &[])
    }

    /// The enumerable own keys of an ordinary object whose properties are
    /// all enumerable and whose shape has a key plan: exactly the plan's
    /// keys, in its order (as in `enumerable_own_string_keys`). `None` for
    /// every other object.
    pub(crate) fn plain_enumerable_keys(&self, o: &JsObject) -> Option<Rc<[PropertyKey]>> {
        let b = o.borrow();
        if !matches!(b.internal, Internal::Ordinary) || !b.all_own_enumerable() {
            return None;
        }
        b.own_shape()?.forin_plan().cloned()
    }

    /// Own enumerable keys, skipping `excluded` BEFORE any per-key descriptor
    /// access (CopyDataProperties: a proxy source must not observe a
    /// [[GetOwnProperty]] for an excluded key).
    pub fn enumerable_own_keys_excluding(
        &mut self,
        o: &JsObject,
        excluded: &[PropertyKey],
    ) -> Result<Vec<PropertyKey>, Value> {
        if let Some(plan) = self.plain_enumerable_keys(o) {
            return Ok(plan
                .iter()
                .filter(|k| !excluded.contains(k))
                .cloned()
                .collect());
        }
        let keys = self.own_property_keys(o)?;
        let is_proxy = matches!(o.borrow().internal, Internal::Proxy(_));
        let mut out = Vec::new();
        for k in keys {
            if excluded.contains(&k) {
                continue;
            }
            let enumerable = if is_proxy {
                let desc = self.proxy_get_own_descriptor(o, &k)?;
                match &desc {
                    Value::Object(_) => {
                        let e = self.get_prop(&desc, &PropertyKey::str("enumerable"))?;
                        self.to_boolean(&e)
                    }
                    _ => false,
                }
            } else {
                self.ordinary_own_key_enumerable(o, &k)
            };
            if enumerable {
                out.push(k);
            }
        }
        Ok(out)
    }

    /// A new iteration position over the Map or Set `coll`, starting at
    /// `at`, kept right by [`Vm::coll_removed`] while it is alive.
    pub(crate) fn coll_cursor(&self, coll: &JsObject, at: usize) -> Rc<std::cell::Cell<usize>> {
        let cell = Rc::new(std::cell::Cell::new(at));
        let mut t = self.coll_cursors.borrow_mut();
        // Dead positions (finished or dropped iterators) are swept once as
        // many have been added as were alive after the last sweep.
        if t.added >= t.sweep_at {
            t.by_coll.retain(|_, v| {
                v.retain(|w| w.strong_count() > 0);
                !v.is_empty()
            });
            let live: usize = t.by_coll.values().map(Vec::len).sum();
            t.sweep_at = live.max(64);
            t.added = 0;
        }
        t.added += 1;
        t.by_coll
            .entry(coll.ptr_id())
            .or_default()
            .push(Rc::downgrade(&cell));
        cell
    }

    /// The Map or Set `coll` lost the entry at `index` (`None`: all of
    /// them): move every live position past it back.
    pub(crate) fn coll_removed(&self, coll: &JsObject, index: Option<usize>) {
        let mut t = self.coll_cursors.borrow_mut();
        let id = coll.ptr_id();
        let Some(v) = t.by_coll.get_mut(&id) else {
            return;
        };
        v.retain(|w| {
            let Some(c) = w.upgrade() else {
                return false;
            };
            match index {
                Some(i) if c.get() > i => c.set(c.get() - 1),
                Some(_) => {}
                None => c.set(0),
            }
            true
        });
        if v.is_empty() {
            t.by_coll.remove(&id);
        }
    }

    /// Whether `key` names an enumerable own property of the non-Proxy
    /// `obj`: a stored property, or one an exotic object supplies (array
    /// and typed-array elements, string indices, module exports).
    fn ordinary_own_key_enumerable(&self, obj: &JsObject, key: &PropertyKey) -> bool {
        if let Some(p) = obj.borrow().own_get(key) {
            return p.enumerable;
        }
        crate::builtins::fundamental::own_property_descriptor(self, obj, key)
            .is_some_and(|p| p.enumerable)
    }

    /// CopyDataProperties / the `Object.assign` source loop: for each own
    /// key of `src` (in `[[OwnPropertyKeys]]` order, minus `excluded`), read
    /// its descriptor and, if it is still there and enumerable, its value,
    /// and hand both to `put` — key by key, so a getter or a setter that
    /// deletes a later key, or makes it non-enumerable, is seen, and a Proxy
    /// source observes `getOwnPropertyDescriptor`/`get` interleaved.
    pub(crate) fn copy_enumerable_own(
        &mut self,
        src: &JsObject,
        excluded: &[PropertyKey],
        mut put: impl FnMut(&mut Vm, PropertyKey, Value) -> Result<(), Value>,
    ) -> Result<(), Value> {
        let plan = {
            let b = src.borrow();
            if matches!(b.internal, Internal::Ordinary) && b.all_own_enumerable() {
                b.own_shape().and_then(|s| s.forin_plan()).cloned()
            } else {
                None
            }
        };
        if let Some(plan) = plan {
            // An ordinary object's own data property is its own [[Get]]:
            // one lookup gives the descriptor and the value.
            for k in plan.iter() {
                if excluded.contains(k) {
                    continue;
                }
                let val = match src.borrow().own_get(k) {
                    None => continue,
                    Some(p) if !p.enumerable => continue,
                    Some(p) => match &p.kind {
                        PropertyKind::Data { value } => Some(value.clone()),
                        _ => None,
                    },
                };
                let val = match val {
                    Some(v) => v,
                    None => self.get_prop(&Value::Object(*src), k)?,
                };
                put(self, k.clone(), val)?;
            }
            return Ok(());
        }
        for k in self.own_property_keys(src)? {
            if excluded.contains(&k) || !self.own_key_enumerable(src, &k)? {
                continue;
            }
            let val = self.get_prop(&Value::Object(*src), &k)?;
            put(self, k, val)?;
        }
        Ok(())
    }

    /// Whether `key` is an enumerable own property of `obj` (proxy-aware). Used
    /// by `Object.values`/`entries` so the `[[GetOwnProperty]]` check and the
    /// subsequent `[[Get]]` interleave per key, matching the spec's observable
    /// EnumerableOwnProperties order.
    pub fn own_key_enumerable(&mut self, obj: &JsObject, key: &PropertyKey) -> Result<bool, Value> {
        if matches!(obj.borrow().internal, Internal::Proxy(_)) {
            let desc = self.proxy_get_own_descriptor(obj, key)?;
            return Ok(match &desc {
                Value::Object(_) => {
                    let e = self.get_prop(&desc, &PropertyKey::str("enumerable"))?;
                    self.to_boolean(&e)
                }
                _ => false,
            });
        }
        Ok(self.ordinary_own_key_enumerable(obj, key))
    }

    /// `Object.keys` of an ordinary object whose shape has a key plan
    /// (see [`Vm::enumerable_own_string_keys`]) and whose properties are
    /// all enumerable, as the values of the array it returns. `None` for
    /// every other object.
    pub(crate) fn plain_enumerable_key_values(&self, obj: &JsObject) -> Option<Vec<Value>> {
        let b = obj.borrow();
        if !matches!(b.internal, Internal::Ordinary) || !b.all_own_enumerable() {
            return None;
        }
        let plan = b.own_shape()?.forin_plan()?;
        let mut out = Vec::with_capacity(plan.len());
        for k in plan.iter() {
            if let PropertyKey::Str(s) = k {
                out.push(Value::String(s.clone()));
            }
        }
        Some(out)
    }

    /// Enumerable own string keys (for `Object.keys`, `for-in` own portion).
    pub fn enumerable_own_string_keys(&self, obj: &JsObject) -> Vec<JsString> {
        {
            // An ordinary object whose shape has a key plan (string keys
            // only, none an index, so slot order is key order) and whose
            // properties are all enumerable: the plan is the answer. The
            // general path below builds the full key list, sorts out index
            // keys, and looks every key up again for its attributes.
            let b = obj.borrow();
            if matches!(b.internal, Internal::Ordinary) && b.all_own_enumerable() {
                if let Some(plan) = b.own_shape().and_then(|s| s.forin_plan()) {
                    let mut out = Vec::with_capacity(plan.len());
                    for k in plan.iter() {
                        if let PropertyKey::Str(s) = k {
                            out.push(s.clone());
                        }
                    }
                    return out;
                }
            }
        }
        let keys = self.own_keys(obj);
        let b = obj.borrow();
        let mut out = Vec::new();
        for k in keys {
            if let PropertyKey::Str(s) = &k {
                // A reified `props` entry shadows the exotic index slot, so its
                // enumerable flag wins over the implicit dense-element default.
                let enumerable = match b.own_get(&k) {
                    Some(p) => p.enumerable,
                    None => match &b.internal {
                        Internal::Array(_) if k.array_index().is_some() => true,
                        Internal::StringObj(_) if k.array_index().is_some() => true,
                        Internal::TypedArray(_) if k.array_index().is_some() => true,
                        // Module Namespace exports are {enumerable: true}
                        // data properties.
                        Internal::ModuleNamespace(ns) => ns.exports.contains_key(s),
                        _ => false,
                    },
                };
                if enumerable {
                    out.push(s.clone());
                }
            }
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    Number,
    String,
    Default,
}

impl Vm {
    /// Release everything this VM holds: host callbacks, queued work, and
    /// every object on its heap (the slots go back to the thread's pool for
    /// the next VM). Dropping the VM does the same; `dispose` exists for
    /// embedders that want the memory back before the `Vm` value itself
    /// goes away. The `Vm` must not be used after `dispose`.
    pub fn dispose(&mut self) {
        self.microtasks.clear();
        self.pending_host.clear();
        self.unhandled_rejections.clear();
        self.console_log.clear();
        // The suspension classifier is a host closure; drop it with the rest of
        // the host-owned state so a disposed VM holds nothing of the embedder.
        self.effect_suspend = None;
        self.suspended_effects.clear();
        self.dynamic_import = None;
        self.module_registry = None;
        self.gc_cell_roots.clear();
        self.global_lexicals.clear();
        self.template_cache.clear();
        self.module_capture = None;
        self.gc_parked.clear();
        self.gc_temp_roots.clear();
        self.host_roots.borrow_mut().clear();
        self.host_module_roots.clear();
        self.release_heap();
    }
}

#[derive(Clone, Copy)]
pub enum ErrorKind {
    Error,
    Type,
    Range,
    Reference,
    Syntax,
    Uri,
}
impl ErrorKind {
    pub fn name(self) -> &'static str {
        match self {
            ErrorKind::Error => "Error",
            ErrorKind::Type => "TypeError",
            ErrorKind::Range => "RangeError",
            ErrorKind::Reference => "ReferenceError",
            ErrorKind::Syntax => "SyntaxError",
            ErrorKind::Uri => "URIError",
        }
    }
}

fn key_display(key: &PropertyKey) -> String {
    match key {
        PropertyKey::Str(s) => s.as_str().to_string(),
        PropertyKey::Sym(s) => format!("Symbol({})", s.description().unwrap_or("")),
    }
}

// =========================================================================
// Numeric helpers
// =========================================================================

/// Whether `s` is a CanonicalNumericIndexString (a string that round-trips
/// through ToNumber→ToString, e.g. "0", "1.5", "-0", "NaN", "Infinity"). Used by
/// typed-array exotic access to decide whether a non-index key is numeric.
pub fn is_canonical_numeric(s: &str) -> bool {
    if s == "-0" || s == "NaN" || s == "Infinity" || s == "-Infinity" {
        return true;
    }
    match s.parse::<f64>() {
        Ok(n) => number_to_string(n) == s,
        Err(_) => false,
    }
}

/// Magnitude below which `n as i64` is exact for every truncated value (2^63):
/// the `ToInt32`/`ToUint32` fast path below reads the low 32 bits of that
/// integer instead of reducing through `f64::rem_euclid` (a libm `fmod`
/// call — ~250 instructions, and the dominant cost of every `>>> 0` / `| 0`
/// on a value outside the i32 range, e.g. an LCG step).
const INT64_EXACT: f64 = 9_223_372_036_854_775_808.0;

#[inline]
pub fn to_int32(n: f64) -> i32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    if n.abs() < INT64_EXACT {
        // `as i64` truncates toward zero (== `trunc`), and the i64→i32 cast
        // keeps the low 32 bits — exactly the spec's modulo-2^32 reduction
        // followed by the signed reinterpretation, for negatives too.
        return (n as i64) as i32;
    }
    let n = n.trunc();
    let m = n.rem_euclid(4294967296.0);
    let m = if m >= 2147483648.0 {
        m - 4294967296.0
    } else {
        m
    };
    m as i32
}

#[inline]
pub fn to_uint32(n: f64) -> u32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    if n.abs() < INT64_EXACT {
        // See `to_int32`: the i64→u32 cast is the modulo-2^32 reduction.
        return (n as i64) as u32;
    }
    let n = n.trunc();
    n.rem_euclid(4294967296.0) as u32
}

pub fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Non-decimal integer literals: accumulate in f64 so arbitrarily long
    // digit strings round like the spec's mathematical value instead of
    // failing an i64 parse.
    let radix_value = |digits: &str, radix: u32| -> f64 {
        if digits.is_empty() {
            return f64::NAN;
        }
        let mut acc = 0.0f64;
        for c in digits.chars() {
            match c.to_digit(radix) {
                Some(d) => acc = acc * radix as f64 + d as f64,
                None => return f64::NAN,
            }
        }
        acc
    };
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return radix_value(hex, 16);
    }
    if let Some(oct) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return radix_value(oct, 8);
    }
    if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return radix_value(bin, 2);
    }
    // Rust's f64 parser accepts forms the StrNumericLiteral grammar does not
    // ("inf", "infinity" in any case, "nan"); only decimal digits, sign, dot,
    // and exponent markers may reach it.
    if t.bytes()
        .any(|b| !matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// Append Number::toString(n) to `out`. Integral |n| <= 2^53 — every such
/// f64 is exact and its plain decimal digits ARE the spec's shortest
/// round-trip form — formats directly into the buffer, skipping the grisu +
/// `format!` machinery (`String(2**60)`-class values, where the shortest
/// form is NOT the exact integer, stay on the slow path). Hot in
/// JSON.stringify.
pub fn push_number_string(n: f64, out: &mut String) {
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
        let mut i = n as i64; // -0.0 casts to 0: prints "0" like the spec
        if i < 0 {
            out.push('-');
            i = -i;
        }
        let mut buf = [0u8; 16]; // 2^53 has 16 digits
        let mut p = buf.len();
        loop {
            p -= 1;
            buf[p] = b'0' + (i % 10) as u8;
            i /= 10;
            if i == 0 {
                break;
            }
        }
        // Digits are ASCII by construction; pushing them as `char`s is the
        // validation-free way to get them into a `String` without `unsafe`
        // (the `from_utf8` check cost more than the formatting itself).
        out.reserve(buf.len() - p);
        for &d in &buf[p..] {
            out.push(d as char);
        }
    } else {
        out.push_str(&number_to_string(n));
    }
}

/// [`push_number_string`] writing into a byte buffer (the JSON serializer's
/// single UTF-8 output buffer): same output, no intermediate `String` on the
/// integer fast path.
pub fn push_number_bytes(n: f64, out: &mut Vec<u8>) {
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
        let mut i = n as i64; // -0.0 casts to 0: prints "0" like the spec
        if i < 0 {
            out.push(b'-');
            i = -i;
        }
        let mut buf = [0u8; 16]; // 2^53 has 16 digits
        let mut p = buf.len();
        loop {
            p -= 1;
            buf[p] = b'0' + (i % 10) as u8;
            i /= 10;
            if i == 0 {
                break;
            }
        }
        out.extend_from_slice(&buf[p..]);
    } else {
        out.extend_from_slice(number_to_string(n).as_bytes());
    }
}

/// ECMAScript Number::toString (radix 10).
pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    // Integral |n| <= 2^53: exact, and the plain decimal digits ARE the
    // spec's shortest round-trip form (same reasoning as
    // `push_number_string`). This is the common case — loop counters,
    // indices, string concatenation with integers — and skips the grisu
    // `format!("{:e}")` + mantissa-filter + format_decimal allocations.
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
        let mut out = String::new();
        push_number_string(n, &mut out);
        return out;
    }
    let neg = n < 0.0;
    let abs = n.abs();
    // Rust's `{:e}` is a correct shortest round-trip representation, giving the
    // minimal decimal digit string `s` and an exponent. We then format per the
    // ECMAScript Number::toString algorithm (digits `s`, `k = s.len()`, and
    // `n = exp + 1`).
    let sci = format!("{abs:e}");
    let (mant, exp_str) = sci.split_once('e').expect("scientific notation has 'e'");
    let exp: i32 = exp_str.parse().expect("valid exponent");
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let nn = exp + 1;
    let body = format_decimal(&digits, k, nn);
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

/// Format the digit string `s` (length `k`, value `s × 10^(n-k)`) per the
/// ECMAScript Number::toString rules.
fn format_decimal(s: &str, k: i32, n: i32) -> String {
    if k <= n && n <= 21 {
        // Integer: all digits followed by n-k zeros.
        let mut out = String::with_capacity(n as usize);
        out.push_str(s);
        out.extend(std::iter::repeat_n('0', (n - k) as usize));
        out
    } else if 0 < n && n <= 21 {
        // Decimal point inside the digits.
        let i = n as usize;
        format!("{}.{}", &s[..i], &s[i..])
    } else if -6 < n && n <= 0 {
        // 0.00…0 followed by all digits.
        format!("0.{}{}", "0".repeat((-n) as usize), s)
    } else {
        // Exponential form.
        let e = n - 1;
        let sign = if e >= 0 { "+" } else { "-" };
        let mantissa = if k == 1 {
            s.to_string()
        } else {
            format!("{}.{}", &s[..1], &s[1..])
        };
        format!("{mantissa}e{sign}{}", e.abs())
    }
}
