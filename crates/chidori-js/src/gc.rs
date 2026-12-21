//! Tracing garbage collection for the object heap.
//!
//! Every JS object lives in a heap slot ([`GcBox`]) owned by one VM. A
//! [`JsObject`] is a plain copyable reference to its slot: passing objects
//! around does no reference counting, and nothing is freed when a handle goes
//! away. Instead the collector periodically *traces* the heap — it starts
//! from the VM's roots, marks every object reachable from them, and reclaims
//! every slot it did not reach, cycles included.
//!
//! # Memory safety
//!
//! The collector is written entirely in safe Rust. Slots are allocated in
//! chunks that are intentionally never returned to the allocator
//! (`Box::leak`), which is what lets a handle be an ordinary `&'static`
//! reference; a reclaimed slot has its contents dropped and replaced by an
//! empty object, and goes onto a free list for reuse. So no handle can ever
//! point at freed memory, whatever the collector does. Free slots are kept
//! per thread and reused by every later VM on that thread.
//!
//! What the collector must still get right is *liveness*: reclaiming an
//! object some live handle still refers to would not corrupt memory, but the
//! handle would then observe an empty (or reused) object. That is ruled out
//! by collecting only when every live handle is visible:
//!
//! * **Roots.** VM state (realm, microtask queue, module registry, pools,
//!   caches), every interpreter frame, values pinned in
//!   `Vm::gc_temp_roots`, and every [`Rooted`] value are traced. The
//!   destructuring in [`Vm::trace_roots`], [`Frame`]'s tracer and the
//!   object tracer is exhaustive, so adding a field without deciding how it
//!   is traced does not compile.
//! * **Frames.** An interpreter frame is a Rust local while it runs. A frame
//!   that makes a collectable call first *parks* itself in
//!   `Vm::gc_parked`; the collector only runs when every running frame is
//!   either parked or is the frame asking for the collection
//!   (`gc_parked.len() + 1 == gc_running_frames`). The register loop runs
//!   a chain of script calls in one activation: the callers hang off the
//!   frame it is running (`Frame::caller`) and are traced with it.
//! * **Native code.** Rust builtins keep handles in locals the collector
//!   cannot see, so anything a native function calls runs with collection
//!   blocked (`Vm::gc_block`). The same holds for every call into the
//!   interpreter that is not one of the audited collectable paths:
//!   [`Vm::run_frame`] blocks, `Vm::run_frame_gc` does not.
//! * **Captures.** A native closure must not capture a bare handle: the
//!   constructors require `UnwindSafe`, which handles (and `Rc<RefCell<_>>`
//!   state) do not satisfy. A capture is held through [`Rooted`] (traced) or
//!   asserted handle-free with [`NoGc`].
//! * **Hosts.** Objects a host allocates, and values an entry point returns
//!   to it, while no VM code is running are pinned in `Vm::host_roots`
//!   until [`Vm::release_host_roots`].
//!
//! WeakMap/WeakSet entries are not traced through their keys: a WeakMap
//! value is marked only once its key is (ephemeron semantics, iterated to a
//! fixpoint), and the sweep drops every entry whose key died.

use std::cell::{Cell, RefCell};
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::rc::{Rc, Weak};

use crate::realm::Realm;
use crate::value::{
    BoundFunction, BytecodeFunction, DataViewData, FunctionInner, HelperKind, Internal, IterState,
    IteratorHelperData, JsObject, NamespaceData, NativeFunction, ObjectData, PrivateElement,
    Property, PropertyKind, ProxyData, RegExpStringIterData, TypedArrayData, Value,
};
use crate::vm::{
    AsyncGenRequest, Completion, Frame, GeneratorData, GeneratorState, GlobalLexical, Microtask,
    PromiseData, PromiseState, Reaction, Vm,
};

/// Minimum allocations between automatic collections. The trigger is re-armed
/// to `max(GC_AUTO_FLOOR, GC_GROWTH * live)` after every collection, so a collection
/// (which is O(live)) happens at most once per that many allocations —
/// amortized O(1) work per allocation regardless of heap size.
pub(crate) const GC_AUTO_FLOOR: usize = 8192;

/// Allocations allowed before the next automatic collection, as a multiple
/// of the objects that survived the last one. A collection costs time in
/// proportion to the survivors, so collector time per allocation falls as
/// this rises, and the heap's high-water mark rises with it.
const GC_GROWTH: usize = 2;

/// How many dead objects left in free slots are torn down at a time, as
/// the first of them is about to be reused. Enough of them that the
/// processor overlaps their reads; few enough that what the batch touched
/// is still in the cache when the last of its slots is given out.
const TEARDOWN_BATCH: usize = 256;

/// How many objects the mark loop takes off the worklist at a time.
const MARK_BATCH: usize = 16;

/// Slots allocated at a time when the free lists are empty.
const CHUNK: usize = 256;

/// `GcBox::heap` of a slot on a free list.
const HEAP_FREE: u32 = 0;
/// `GcBox::heap` of an object allocated outside any VM ([`JsObject::new`]).
const HEAP_UNOWNED: u32 = u32::MAX;

/// One heap slot: an object's data, the epoch of the collection that last
/// marked it, and the id of the heap that owns it.
///
/// The slot is two cache lines and starts on one. A property read needs the
/// borrow flag, the shape and slot pointers and the object's kind; the field
/// order here and in [`ObjectData`] puts all of them in the first line.
#[repr(C, align(64))]
pub struct GcBox {
    mark: Cell<u32>,
    heap: Cell<u32>,
    pub(crate) cell: RefCell<ObjectData>,
}

impl GcBox {
    /// Whether the slot currently holds an object (it is not on a free list).
    #[inline]
    pub(crate) fn is_live(&self) -> bool {
        self.heap.get() != HEAP_FREE
    }
}

#[derive(Default)]
struct RootTable {
    roots: Vec<Weak<dyn Trace>>,
    compact_at: usize,
}

thread_local! {
    /// Free slots not currently assigned to a VM. Chunks are never freed, so
    /// slots released by a finished VM are reused by the next one.
    static POOL: RefCell<Vec<&'static GcBox>> = const { RefCell::new(Vec::new()) };
    static NEXT_HEAP: Cell<u32> = const { Cell::new(1) };
    /// Bumped whenever slots are freed on this thread (a sweep that
    /// reclaims anything, a heap released): while it stays put, a slot
    /// holds the same object it did, so a cache may know an object by its
    /// slot's address and the epoch it saw it at.
    static SLOT_EPOCH: Cell<u64> = const { Cell::new(0) };
    /// Every live [`Rooted`] value on this thread.
    static ROOTS: RefCell<RootTable> = RefCell::new(RootTable::default());
}

/// See `SLOT_EPOCH`.
#[inline(always)]
pub(crate) fn slot_epoch() -> u64 {
    SLOT_EPOCH.with(|e| e.get())
}

fn bump_slot_epoch() {
    SLOT_EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
}

/// Read, for each slot of a batch about to be torn down, what the teardown
/// will read first (the slot itself and the start of its buffers), in one
/// short loop: those reads do not depend on one another, so they are under
/// way together, where the teardown loop, whose every step calls into the
/// drop code, would wait for each in turn. Only reads.
#[inline]
fn touch_slots(batch: &[&'static GcBox]) {
    let mut touched = 0;
    for slot in batch {
        if let Ok(b) = slot.cell.try_borrow() {
            touched ^= b.trace_touch();
        }
    }
    std::hint::black_box(touched);
}

/// Dead objects dropped at a time where the allocator is not about to reuse
/// their slots ([`Vm::purge_stale`], [`Vm::release_heap`]).
const DROP_BATCH: usize = 64;

/// Replace the contents of each of `slots` with an empty object, a batch at
/// a time ([`touch_slots`]). `slots` must already be off the object list
/// (flagged free), so no dead object counts as live while a destructor runs.
fn drop_contents(slots: &[&'static GcBox]) {
    for batch in slots.chunks(DROP_BATCH) {
        touch_slots(batch);
        for slot in batch {
            if let Ok(mut b) = slot.cell.try_borrow_mut() {
                *b = ObjectData::dead();
            }
        }
    }
}

/// Move a batch of free slots into `into`, allocating a new chunk when the
/// thread pool is empty.
fn refill(into: &mut Vec<&'static GcBox>) {
    POOL.with(|p| {
        let mut p = p.borrow_mut();
        let n = p.len().min(CHUNK);
        let at = p.len() - n;
        into.extend(p.drain(at..));
    });
    if into.is_empty() {
        let chunk: Vec<GcBox> = (0..CHUNK)
            .map(|_| GcBox {
                cell: RefCell::new(ObjectData::dead()),
                mark: Cell::new(0),
                heap: Cell::new(HEAP_FREE),
            })
            .collect();
        // Deliberately leaked: a slot's memory is never returned to the
        // allocator, which is what makes `&'static GcBox` handles sound.
        let chunk: &'static [GcBox] = Box::leak(chunk.into_boxed_slice());
        into.extend(chunk.iter());
    }
}

/// Allocate an object owned by no VM. See [`JsObject::new`].
pub(crate) fn alloc_unowned(data: ObjectData) -> JsObject {
    let slot = POOL.with(|p| p.borrow_mut().pop()).unwrap_or_else(|| {
        let mut batch = Vec::new();
        refill(&mut batch);
        let slot = batch.pop().expect("refill yields at least one slot");
        POOL.with(|p| p.borrow_mut().append(&mut batch));
        slot
    });
    slot.cell.replace(data);
    slot.heap.set(HEAP_UNOWNED);
    slot.mark.set(0);
    JsObject(slot)
}

fn next_heap_id() -> u32 {
    NEXT_HEAP.with(|n| {
        let id = n.get();
        // Skip the two reserved ids if the counter ever wraps.
        n.set(if id >= HEAP_UNOWNED - 1 { 1 } else { id + 1 });
        id
    })
}

/// The object lists of one VM's heap.
#[derive(Default)]
pub(crate) struct HeapLists {
    /// Every object this VM owns.
    objects: Vec<JsObject>,
    /// Free slots ready for allocation, taken from the end. A slot here
    /// may still hold what its last object left behind (see `stale`).
    free: Vec<&'static GcBox>,
    /// The part of `free` whose slots still hold the contents of the dead
    /// objects they were reclaimed from: the last collection left those to
    /// be torn down, from the end, as the allocator reaches them
    /// (`Vm::tear_down_batch`), or by `Vm::purge_stale`.
    stale: std::ops::Range<usize>,
    /// Stress mode only: reclaimed slots that are never reused, so a stale
    /// handle is caught by the liveness assertion instead of silently
    /// observing a new object.
    quarantine: Vec<&'static GcBox>,
}

// ---------------------------------------------------------------------------
// Tracing
// ---------------------------------------------------------------------------

/// A value the collector can walk to find the objects it refers to.
pub trait Trace {
    fn trace(&self, t: &mut Tracer);
}

/// The mark phase's state: the grey worklist plus the weak collections seen
/// so far.
pub struct Tracer {
    heap: u32,
    epoch: u32,
    work: Vec<JsObject>,
    weak: Vec<JsObject>,
    /// Set when something that had to be read was mutably borrowed. The
    /// collection is then abandoned (nothing is swept).
    aborted: bool,
}

impl Tracer {
    /// Mark `o` and queue it for scanning. Objects of another heap, and free
    /// slots, are ignored.
    #[inline]
    pub fn obj(&mut self, o: JsObject) {
        let b = o.0;
        if b.heap.get() == self.heap && b.mark.get() != self.epoch {
            b.mark.set(self.epoch);
            self.work.push(o);
        }
    }

    #[inline]
    pub fn value(&mut self, v: &Value) {
        if let Value::Object(o) = v {
            self.obj(*o);
        }
    }

    #[inline]
    fn marked(&self, o: JsObject) -> bool {
        // An object of another heap is not ours to judge: treat it as live.
        o.0.heap.get() != self.heap || o.0.mark.get() == self.epoch
    }
}

impl Trace for JsObject {
    #[inline]
    fn trace(&self, t: &mut Tracer) {
        t.obj(*self);
    }
}

impl Trace for Value {
    #[inline]
    fn trace(&self, t: &mut Tracer) {
        t.value(self);
    }
}

impl<T: Trace> Trace for Option<T> {
    fn trace(&self, t: &mut Tracer) {
        if let Some(v) = self {
            v.trace(t);
        }
    }
}

impl<T: Trace> Trace for [T] {
    fn trace(&self, t: &mut Tracer) {
        for v in self {
            v.trace(t);
        }
    }
}

impl<T: Trace> Trace for Vec<T> {
    fn trace(&self, t: &mut Tracer) {
        self.as_slice().trace(t);
    }
}

impl<T: Trace> Trace for std::collections::VecDeque<T> {
    fn trace(&self, t: &mut Tracer) {
        for v in self {
            v.trace(t);
        }
    }
}

impl<T: Trace + ?Sized> Trace for Box<T> {
    fn trace(&self, t: &mut Tracer) {
        (**self).trace(t);
    }
}

impl<T: Trace + ?Sized> Trace for Rc<T> {
    fn trace(&self, t: &mut Tracer) {
        (**self).trace(t);
    }
}

impl<T: Trace + ?Sized> Trace for RefCell<T> {
    fn trace(&self, t: &mut Tracer) {
        match self.try_borrow() {
            Ok(v) => v.trace(t),
            Err(_) => t.aborted = true,
        }
    }
}

impl<T: Trace> Trace for std::cell::OnceCell<T> {
    fn trace(&self, t: &mut Tracer) {
        if let Some(v) = self.get() {
            v.trace(t);
        }
    }
}

impl<T: Trace + Copy> Trace for Cell<T> {
    fn trace(&self, t: &mut Tracer) {
        self.get().trace(t);
    }
}

impl<A: Trace, B: Trace> Trace for (A, B) {
    fn trace(&self, t: &mut Tracer) {
        self.0.trace(t);
        self.1.trace(t);
    }
}

impl<A: Trace, B: Trace, C: Trace> Trace for (A, B, C) {
    fn trace(&self, t: &mut Tracer) {
        self.0.trace(t);
        self.1.trace(t);
        self.2.trace(t);
    }
}

impl<K, V: Trace, S> Trace for std::collections::HashMap<K, V, S> {
    fn trace(&self, t: &mut Tracer) {
        for v in self.values() {
            v.trace(t);
        }
    }
}

impl<K, V: Trace, S> Trace for indexmap::IndexMap<K, V, S> {
    fn trace(&self, t: &mut Tracer) {
        for v in self.values() {
            v.trace(t);
        }
    }
}

/// Types that never hold an object handle.
macro_rules! trace_nothing {
    ($($ty:ty),* $(,)?) => {
        $(impl Trace for $ty {
            #[inline]
            fn trace(&self, _t: &mut Tracer) {}
        })*
    };
}
trace_nothing!(
    (),
    bool,
    u8,
    u16,
    u32,
    u64,
    usize,
    i32,
    i64,
    f64,
    String,
    str,
    crate::value::JsString,
    crate::value::JsSymbol,
    crate::value::PropertyKey,
    serde_json::Value,
);

// ---------------------------------------------------------------------------
// Rooted / NoGc
// ---------------------------------------------------------------------------

/// A value kept alive, and traced, for as long as the handle exists.
///
/// This is how anything outside the heap holds on to objects: a native
/// closure's captures, host state, a callback registry. `Rooted<T>` derefs to
/// `T`, and `.clone()` on it clones the *inner* value (the handle itself is
/// duplicated with [`Rooted::share`]), so most code using the capture does
/// not change.
///
/// A rooted value is a root for every collection: an object that reaches the
/// native function whose closure roots it forms a cycle the collector cannot
/// reclaim. Keep rooted state small and prefer storing object references in
/// the heap (properties, internal slots) where that is an option.
pub struct Rooted<T: Trace + 'static>(Rc<T>);

impl<T: Trace + 'static> Rooted<T> {
    pub fn new(value: T) -> Rooted<T> {
        let rc = Rc::new(value);
        let weak: Weak<dyn Trace> = Rc::<T>::downgrade(&rc);
        push_root(weak);
        Rooted(rc)
    }

    /// Another handle to the same rooted value.
    pub fn share(&self) -> Rooted<T> {
        Rooted(self.0.clone())
    }
}

/// Register a shared value as a root without changing how it is held: it is
/// traced by every collection for as long as some `Rc` to it is alive. For
/// state that already lives in an `Rc` with its own (weak) sharing
/// discipline; everything else uses [`Rooted`].
pub fn register_root<T: Trace + 'static>(rc: &Rc<T>) {
    let weak: Weak<dyn Trace> = Rc::<T>::downgrade(rc);
    push_root(weak);
}

fn push_root(weak: Weak<dyn Trace>) {
    ROOTS.with(|r| {
        let mut r = r.borrow_mut();
        r.roots.push(weak);
        // Amortized compaction of roots that have been dropped.
        if r.roots.len() >= r.compact_at {
            r.roots.retain(|w| w.strong_count() > 0);
            r.compact_at = (r.roots.len() * 2).max(1 << 10);
        }
    });
}

impl<T: Trace + 'static> std::ops::Deref for Rooted<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Trace + 'static> UnwindSafe for Rooted<T> {}
impl<T: Trace + 'static> RefUnwindSafe for Rooted<T> {}

/// Asserts that the wrapped value holds no object handles (and never will),
/// so a native closure may capture it without the collector tracing it.
///
/// The native-function constructors reject closures that capture handles or
/// shared mutable state directly; state that genuinely contains no objects —
/// counters, host resources, compiled code — is wrapped in `NoGc` to say so.
/// Wrapping something that does hold a handle lets the collector reclaim an
/// object still in use (it would then read as an empty object).
#[derive(Clone, Copy, Default)]
pub struct NoGc<T>(pub T);

impl<T> std::ops::Deref for NoGc<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for NoGc<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T> UnwindSafe for NoGc<T> {}
impl<T> RefUnwindSafe for NoGc<T> {}

impl<T> Trace for NoGc<T> {
    #[inline]
    fn trace(&self, _t: &mut Tracer) {}
}

// ---------------------------------------------------------------------------
// Allocation and collection
// ---------------------------------------------------------------------------

impl Vm {
    pub(crate) fn new_heap_id() -> u32 {
        next_heap_id()
    }

    /// Allocate an object on this VM's heap. All engine allocation paths
    /// funnel here.
    #[inline]
    pub fn alloc(&self, data: ObjectData) -> JsObject {
        let slot;
        let torn_from = {
            let mut lists = self.gc_lists.borrow_mut();
            slot = match lists.free.pop() {
                Some(s) => s,
                None => {
                    refill(&mut lists.free);
                    lists.stale = 0..0;
                    lists.free.pop().expect("refill yields at least one slot")
                }
            };
            lists.objects.push(JsObject(slot));
            // Its position is in the part of the list not torn down yet.
            (lists.free.len() < lists.stale.end).then_some(slot)
        };
        if let Some(first) = torn_from {
            self.tear_down_batch(first);
        }
        ObjectData::install(&mut slot.cell.borrow_mut(), data);
        slot.heap.set(self.heap_id);
        slot.mark.set(0);
        let o = JsObject(slot);
        self.note_alloc(o);
        o
    }

    /// Tear down the dead object in `first`, a slot just taken off the free
    /// list, and those in the slots that will be taken next (see the sweep
    /// in [`Vm::collect`]).
    ///
    /// A batch at a time, not one object per allocation: the reads of the
    /// dead objects, their property buffers and what those refer to do not
    /// depend on one another, so in one loop the processor has several
    /// under way at once, and the slots it leaves behind are in the cache
    /// when the allocations that follow write them.
    #[cold]
    #[inline(never)]
    fn tear_down_batch(&self, first: &'static GcBox) {
        let mut batch = [first; TEARDOWN_BATCH];
        let n = {
            let mut lists = self.gc_lists.borrow_mut();
            let end = lists.free.len();
            let start = end
                .saturating_sub(TEARDOWN_BATCH - 1)
                .max(lists.stale.start)
                .min(end);
            batch[1..=end - start].copy_from_slice(&lists.free[start..end]);
            lists.stale.end = start;
            if lists.stale.is_empty() {
                lists.stale = 0..0;
            }
            end - start + 1
        };
        touch_slots(&batch[..n]);
        // Not under the borrow of the lists: destructors run here.
        for slot in &batch[..n] {
            if let Ok(mut b) = slot.cell.try_borrow_mut() {
                b.retire();
            }
        }
    }

    #[inline]
    fn note_alloc(&self, o: JsObject) {
        let n = self.gc_allocs_since_collect.get() + 1;
        self.gc_allocs_since_collect.set(n);
        if n >= self.gc_auto_threshold.get() {
            self.gc_due.set(true);
        }
        if self.at_host_level() {
            self.host_roots.borrow_mut().push(o);
        }
    }

    /// Whether no VM code is running: the caller is the embedder itself,
    /// whose locals the collector cannot see.
    #[inline]
    pub(crate) fn at_host_level(&self) -> bool {
        self.gc_block == 0 && self.gc_running_frames == 0 && self.gc_entry_depth == 0
    }

    /// Allocate a plain object with the given prototype. Born SHAPED
    /// (docs/js-object-shapes-design.md §3): its key layout lives in the
    /// realm's shared transition tree until a demoting edge (delete,
    /// integer-key spam) reifies a private dictionary.
    pub fn alloc_ordinary(&self, proto: Option<JsObject>) -> JsObject {
        self.alloc(ObjectData::new_shaped(proto, self.realm.shape_root.clone()))
    }

    /// Adopt an object created with [`JsObject::new`] into this VM's heap, so
    /// the collector manages it. A no-op for an object that already belongs
    /// to a heap.
    pub fn track_object(&self, o: &JsObject) {
        if o.0.heap.get() != HEAP_UNOWNED {
            return;
        }
        o.0.heap.set(self.heap_id);
        self.gc_lists.borrow_mut().objects.push(*o);
        self.note_alloc(*o);
    }

    /// Number of objects currently on this VM's heap (test/diagnostic aid).
    /// Counts garbage that has not been collected yet.
    pub fn gc_tracked_live(&self) -> usize {
        self.gc_lists.borrow().objects.len()
    }

    /// Pin a value for the embedder: it is traced until
    /// [`Vm::release_host_roots`]. Values an entry point returns while no VM
    /// code is running are pinned automatically.
    pub fn pin_for_host(&self, v: &Value) {
        if let Value::Object(o) = v {
            self.host_roots.borrow_mut().push(*o);
        }
    }

    /// Unpin everything pinned for the embedder. Call it when the embedder
    /// holds no object handle it has not rooted itself ([`Rooted`]); a
    /// long-lived VM whose host allocates objects should call it between
    /// units of work so those objects can be reclaimed.
    pub fn release_host_roots(&mut self) {
        self.host_roots.borrow_mut().clear();
        self.host_module_roots.clear();
    }

    /// How many collections this VM has completed.
    pub fn gc_collection_count(&self) -> usize {
        self.gc_collections.get() as usize
    }

    /// How many collections were abandoned because an object was mutably
    /// borrowed when the collector reached it.
    pub fn gc_aborted_count(&self) -> usize {
        self.gc_aborted.get() as usize
    }

    /// Collect every `n` allocations instead of on the adaptive schedule, and
    /// never reuse a reclaimed slot (so a missing root trips the liveness
    /// assertion). `0` restores normal operation. A testing aid.
    pub fn set_gc_stress(&mut self, n: usize) {
        self.gc_stress = n;
        if n > 0 {
            self.gc_auto_threshold.set(n);
        } else {
            self.gc_auto_threshold.set(GC_AUTO_FLOOR);
        }
    }

    /// Run a collection if automatic collection is enabled, enough
    /// allocation has happened since the last one, and the VM is quiescent.
    /// Cheap when the trigger hasn't fired.
    pub fn maybe_collect_garbage(&mut self) -> usize {
        if !self.gc_auto || !self.gc_due.get() {
            return 0;
        }
        if self.gc_block != 0 || self.gc_running_frames != 0 || !self.gc_parked.is_empty() {
            return 0;
        }
        self.collect(None)
    }

    /// Collect now, if the VM is quiescent: no interpreter frame is running
    /// and no native code is on the Rust stack. Returns the number of
    /// objects reclaimed (0 when the collection could not run).
    pub fn collect_garbage(&mut self) -> usize {
        if self.gc_block != 0 || self.gc_running_frames != 0 || !self.gc_parked.is_empty() {
            return 0;
        }
        let swept = self.collect(None);
        // Asked for by name: the memory is wanted back now, and the VM may
        // sit idle after this.
        self.purge_stale();
        swept
    }

    /// The interpreter's safepoint: called by a running frame (at entry and
    /// on loop back-edges) once a collection is due. Collects only when
    /// every other running frame is parked and no native code is on the
    /// stack; otherwise it returns immediately and the trigger stays armed.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_safepoint(&mut self, frame: &Frame) {
        if !self.gc_auto || self.gc_block != 0 || self.gc_parked.len() + 1 != self.gc_running_frames
        {
            return;
        }
        self.collect(Some(frame));
    }

    /// Mark from the roots (plus `current`, the frame at the safepoint) and
    /// sweep. The caller has established that every live handle is visible.
    fn collect(&mut self, current: Option<&Frame>) -> usize {
        self.gc_due.set(false);
        self.clear_pooled_stale();
        // The for-in cursor hint is a cache; dropping it is cheaper than
        // keeping its object alive.
        self.forin_hint.set(None);

        let epoch = self.gc_epoch.get().wrapping_add(1).max(1);
        self.gc_epoch.set(epoch);
        let mut t = Tracer {
            heap: self.heap_id,
            epoch,
            work: Vec::new(),
            weak: Vec::new(),
            aborted: false,
        };

        self.trace_roots(&mut t);
        if let Some(fr) = current {
            fr.trace(&mut t);
        }
        ROOTS.with(|r| {
            // A rooted value can't create or drop another one while it is
            // being traced, so holding the table borrowed is fine.
            let r = r.borrow();
            for w in &r.roots {
                if let Some(rc) = w.upgrade() {
                    rc.trace(&mut t);
                }
            }
        });

        // Mark to a fixpoint: drain the worklist, then give every weak
        // map entry whose key got marked a chance to mark its value, and
        // repeat until neither step finds anything new.
        loop {
            // Objects come off the worklist a batch at a time. What their
            // traces will read first is touched for the whole batch in one
            // short loop, so those reads, which do not depend on one
            // another, are under way together instead of each trace waiting
            // on memory in turn.
            'drain: loop {
                let n = t.work.len().min(MARK_BATCH);
                if n == 0 {
                    break;
                }
                let mut batch = [None::<JsObject>; MARK_BATCH];
                let at = t.work.len() - n;
                for (dst, o) in batch.iter_mut().zip(t.work.drain(at..)) {
                    *dst = Some(o);
                }
                let mut touched = 0;
                for o in batch.iter().flatten() {
                    if let Ok(b) = o.0.cell.try_borrow() {
                        touched ^= b.trace_touch();
                    }
                }
                std::hint::black_box(touched);
                for o in batch.iter().flatten() {
                    let Ok(b) = o.0.cell.try_borrow() else {
                        t.aborted = true;
                        break 'drain;
                    };
                    if matches!(b.internal, Internal::WeakMap(_) | Internal::WeakSet(_)) {
                        t.weak.push(*o);
                    }
                    b.trace(&mut t);
                }
            }
            if t.aborted {
                break;
            }
            let weak = std::mem::take(&mut t.weak);
            for o in &weak {
                let Ok(b) = o.0.cell.try_borrow() else {
                    t.aborted = true;
                    break;
                };
                if let Internal::WeakMap(m) = &b.internal {
                    for (k, v) in m.iter() {
                        let key_live = match &k.0 {
                            Value::Object(ko) => t.marked(*ko),
                            // Non-object keys (symbols) have no traced
                            // liveness; the value is held strongly.
                            _ => true,
                        };
                        if key_live {
                            t.value(v);
                        }
                    }
                }
            }
            t.weak = weak;
            if t.aborted || t.work.is_empty() {
                break;
            }
        }

        if t.aborted {
            // Something was mutably borrowed: leave the heap untouched and
            // try again after a further half-threshold of allocation.
            self.gc_allocs_since_collect
                .set(self.gc_auto_threshold.get() / 2);
            self.gc_aborted.set(self.gc_aborted.get() + 1);
            return 0;
        }

        // Weak collections that survived drop every entry whose key died.
        for o in &t.weak {
            if let Ok(mut b) = o.0.cell.try_borrow_mut() {
                let live = |v: &Value| match v {
                    Value::Object(ko) => t.marked(*ko),
                    _ => true,
                };
                match &mut b.internal {
                    Internal::WeakMap(m) => m.retain(|k, _| live(&k.0)),
                    Internal::WeakSet(s) => s.retain(|k, _| live(&k.0)),
                    _ => {}
                }
            }
        }

        // Slots the previous collection left holding their dead objects
        // and that were not given out since (fewer objects were allocated
        // than it reclaimed): nothing is kept past a second collection.
        self.purge_stale();

        // Sweep, in two steps so that no dead object still counts as live
        // while a destructor runs: first every unmarked slot leaves the
        // object list and is flagged free, then the contents that are to
        // go now are dropped where they sit.
        //
        // Most are not dropped now. A dead plain object, array or script
        // function is left in its slot until the allocator is about to
        // give the slot out again (`Vm::tear_down_batch`): the allocations
        // then find the slots in the cache and take the dead objects'
        // property buffers for the new ones, where tearing them down here
        // would read every dead object once more, cold, and send each
        // buffer through the allocator and back. Nothing can observe the
        // difference: no live handle refers to a free slot.
        // What is left this way and not reused goes when the VM next comes
        // to rest (`Vm::purge_stale`), and at the latest with the next
        // collection; an object whose teardown has effects outside the
        // heap (see `ObjectData::teardown_can_wait`) never waits.
        let stress = self.gc_stress > 0;
        let mut urgent: Vec<&'static GcBox> = Vec::new();
        let (first, end, live) = {
            let mut lists = self.gc_lists.borrow_mut();
            let HeapLists {
                objects,
                free,
                quarantine,
                stale: _,
            } = &mut *lists;
            let into = if stress { quarantine } else { free };
            let first = into.len();
            objects.retain(|o| {
                if o.0.mark.get() == epoch {
                    return true;
                }
                // Still borrowed by someone: it stays (unmarked objects are
                // reconsidered by the next collection).
                let Ok(b) = o.0.cell.try_borrow_mut() else {
                    return true;
                };
                if stress || !b.teardown_can_wait() {
                    urgent.push(o.0);
                }
                o.0.heap.set(HEAP_FREE);
                into.push(o.0);
                false
            });
            (first, into.len(), objects.len())
        };
        let swept = end - first;
        let threshold = (live * GC_GROWTH).max(GC_AUTO_FLOOR);
        for slot in &urgent {
            if let Ok(mut b) = slot.cell.try_borrow_mut() {
                *b = ObjectData::dead();
            }
        }
        drop(urgent);
        if !stress {
            self.gc_lists.borrow_mut().stale = first..end;
        }
        if swept > 0 {
            // A dictionary-mode prototype cached by an inline cache may have
            // been reclaimed; a new object in its slot must not match.
            crate::value::bump_dict_epoch();
            bump_slot_epoch();
        }

        self.gc_collections.set(self.gc_collections.get() + 1);
        self.gc_allocs_since_collect.set(0);
        if !stress {
            self.gc_auto_threshold.set(threshold);
        }
        swept
    }

    /// Tear down what is left in the free slots the last collection did
    /// not empty (see the sweep in [`Vm::collect`]). Called where the VM
    /// comes to rest, so that an idle VM holds no more than its live
    /// objects and what it allocated since the last collection.
    pub(crate) fn purge_stale(&self) {
        let (range, len) = {
            let mut lists = self.gc_lists.borrow_mut();
            (std::mem::take(&mut lists.stale), lists.free.len())
        };
        let end = range.end.min(len);
        let mut i = range.start;
        while i < end {
            // A batch at a time, and not under the borrow of the lists: a
            // destructor runs here.
            let n = (end - i).min(DROP_BATCH);
            let batch = {
                let lists = self.gc_lists.borrow();
                let taken = &lists.free[i..i + n];
                let mut batch = [taken[0]; DROP_BATCH];
                batch[..n].copy_from_slice(taken);
                batch
            };
            drop_contents(&batch[..n]);
            i += n;
        }
    }

    /// Reclaim every object this VM owns and hand its slots back to the
    /// thread's pool. Runs when the VM is disposed or dropped.
    pub(crate) fn release_heap(&mut self) {
        self.purge_stale();
        let mut lists = std::mem::take(&mut *self.gc_lists.borrow_mut());
        let first_released = lists.free.len();
        // In two steps, as in a collection: every slot is flagged free
        // before the first destructor runs, and each object is then dropped
        // where it sits (moving them all out first took a copy of the
        // whole heap).
        lists.objects.retain(|o| match o.0.cell.try_borrow_mut() {
            Ok(_) => {
                o.0.heap.set(HEAP_FREE);
                true
            }
            // A borrow leaked past the VM's life: abandon the slot
            // rather than reuse it under the borrower.
            Err(_) => {
                o.0.heap.set(HEAP_UNOWNED);
                false
            }
        });
        lists.free.extend(lists.objects.drain(..).map(|o| o.0));
        drop_contents(&lists.free[first_released..]);
        // Compiled code outlives a VM in the per-thread source caches, and its
        // inline caches may name dictionary-mode objects of this heap.
        crate::value::bump_dict_epoch();
        bump_slot_epoch();
        lists.free.append(&mut lists.quarantine);
        // `try_with`: during thread teardown the pool may already be gone,
        // in which case the slots are simply not reused.
        let _ = POOL.try_with(|p| p.borrow_mut().append(&mut lists.free));
    }

    /// Trace every object reference held directly by VM state.
    fn trace_roots(&self, t: &mut Tracer) {
        let Vm {
            realm,
            microtasks,
            symbol_counter: _,
            private_name_counter: _,
            call_depth: _,
            max_call_depth: _,
            pending_host,
            next_host_id: _,
            // Host dispatch, tracing, dynamic import and effect
            // classification are embedder callbacks; anything they keep
            // alive they hold through `Rooted`.
            host: _,
            console_log: _,
            native_new_target,
            unhandled_rejections,
            rng_state: _,
            op_budget: _,
            interrupt: _,
            native_poll: _,
            throw_pos: _,
            module_capture_proto: _,
            module_capture,
            trace_sink: _,
            dynamic_import: _,
            module_registry,
            module_async_order: _,
            clock_ms: _,
            heap_id: _,
            gc_lists: _,
            gc_epoch: _,
            gc_allocs_since_collect: _,
            gc_auto_threshold: _,
            gc_auto: _,
            gc_due: _,
            gc_block: _,
            gc_entry_depth: _,
            gc_running_frames: _,
            gc_parked,
            gc_temp_roots,
            host_roots,
            host_module_roots,
            gc_stress: _,
            gc_collections: _,
            gc_aborted: _,
            gc_cell_roots,
            global_lexicals,
            image_baseline,
            image_units: _,
            effect_suspend: _,
            suspended_effects: _,
            template_cache,
            // Pooled buffers and frames are empty between uses (a pooled
            // frame's stale registers are cleared before tracing starts).
            value_vec_pool: _,
            cell_pool,
            dummy_cell,
            frame_pool: _,
            stack_frame_pool: _,
            dummy_bf,
            #[cfg(feature = "jit")]
                jit_enabled: _,
            #[cfg(feature = "native")]
                native_enabled: _,
            kernel_regs: _,
            // Kernel scratch is only meaningful inside a kernel activation,
            // which contains no safepoint.
            kernel_objs: _,
            kernel_prop_slots: _,
            kernel_callees: _,
            rec_families,
            rec_calls: _,
            forin_pool: _,
            // Weak positions over collections; holds no object.
            coll_cursors: _,
            forin_hint: _,
            // Shapes, a key and prototype-chain levels: no object is kept
            // alive (a dictionary level is pinned by the epoch).
            keyed_adds: _,
            // Shapes and string keys.
            str_finds: _,
            kernel_strs: _,
            json_keys: _,
        } = self;
        realm.trace(t);
        microtasks.trace(t);
        pending_host.trace(t);
        native_new_target.trace(t);
        unhandled_rejections.trace(t);
        module_capture.trace(t);
        module_registry.trace(t);
        gc_parked.trace(t);
        gc_temp_roots.trace(t);
        host_roots.trace(t);
        host_module_roots.trace(t);
        gc_cell_roots.trace(t);
        global_lexicals.trace(t);
        image_baseline.trace(t);
        template_cache.trace(t);
        cell_pool.trace(t);
        dummy_cell.trace(t);
        dummy_bf.trace(t);
        for fam in rec_families {
            fam.funcs.trace(t);
        }
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.release_heap();
    }
}

impl Trace for Realm {
    fn trace(&self, t: &mut Tracer) {
        let Realm {
            global,
            eval_fn,
            math_object,
            math_kernel,
            ta_length_getter,
            array_push,
            array_pop,
            array_values,
            regexp_pristine,
            regexp_pristine_shape: _,
            regexp_shape: _,
            string_char_code_at,
            builtin_iter_next,
            object_proto,
            function_proto,
            array_proto,
            string_proto,
            number_proto,
            boolean_proto,
            symbol_proto,
            bigint_proto,
            error_proto,
            type_error_proto,
            range_error_proto,
            reference_error_proto,
            syntax_error_proto,
            uri_error_proto,
            promise_proto,
            promise_ctor,
            promise_species_getter,
            iterator_proto,
            async_iterator_proto,
            async_from_sync_iterator_proto,
            array_iterator_proto,
            string_iterator_proto,
            map_iterator_proto,
            set_iterator_proto,
            regexp_string_iterator_proto,
            iterator_helper_proto,
            wrap_valid_iterator_proto,
            generator_proto,
            async_generator_proto,
            generator_function_proto,
            async_function_proto,
            async_generator_function_proto,
            map_proto,
            set_proto,
            weak_map_proto,
            weak_set_proto,
            regexp_proto,
            date_proto,
            array_buffer_proto,
            shared_array_buffer_proto,
            data_view_proto,
            typed_array_proto,
            throw_type_error,
            symbol_iterator: _,
            symbol_async_iterator: _,
            symbol_to_primitive: _,
            symbol_to_string_tag: _,
            symbol_has_instance: _,
            symbol_match: _,
            symbol_replace: _,
            symbol_search: _,
            symbol_split: _,
            symbol_match_all: _,
            symbol_species: _,
            symbol_unscopables: _,
            symbol_is_concat_spreadable: _,
            symbol_dispose: _,
            symbol_async_dispose: _,
            symbol_disposable_state: _,
            symbol_async_disposable_state: _,
            symbol_sync_iterator_record: _,
            symbol_array_buffer_shared: _,
            symbol_intl_locale: _,
            symbol_intl_plural_rules: _,
            symbol_intl_number_format: _,
            symbol_stack_start: _,
            symbol_eval_vars: _,
            lazy_sections: _,
            symbol_registry: _,
            shape_root: _,
            fn_shapes: _,
        } = self;
        global.trace(t);
        eval_fn.trace(t);
        math_object.trace(t);
        math_kernel.trace(t);
        ta_length_getter.trace(t);
        array_push.trace(t);
        array_pop.trace(t);
        array_values.trace(t);
        regexp_pristine.trace(t);
        string_char_code_at.trace(t);
        builtin_iter_next.trace(t);
        object_proto.trace(t);
        function_proto.trace(t);
        array_proto.trace(t);
        string_proto.trace(t);
        number_proto.trace(t);
        boolean_proto.trace(t);
        symbol_proto.trace(t);
        bigint_proto.trace(t);
        error_proto.trace(t);
        type_error_proto.trace(t);
        range_error_proto.trace(t);
        reference_error_proto.trace(t);
        syntax_error_proto.trace(t);
        uri_error_proto.trace(t);
        promise_proto.trace(t);
        promise_ctor.trace(t);
        promise_species_getter.trace(t);
        iterator_proto.trace(t);
        async_iterator_proto.trace(t);
        async_from_sync_iterator_proto.trace(t);
        array_iterator_proto.trace(t);
        string_iterator_proto.trace(t);
        map_iterator_proto.trace(t);
        set_iterator_proto.trace(t);
        regexp_string_iterator_proto.trace(t);
        iterator_helper_proto.trace(t);
        wrap_valid_iterator_proto.trace(t);
        generator_proto.trace(t);
        async_generator_proto.trace(t);
        generator_function_proto.trace(t);
        async_function_proto.trace(t);
        async_generator_function_proto.trace(t);
        map_proto.trace(t);
        set_proto.trace(t);
        weak_map_proto.trace(t);
        weak_set_proto.trace(t);
        regexp_proto.trace(t);
        date_proto.trace(t);
        array_buffer_proto.trace(t);
        shared_array_buffer_proto.trace(t);
        data_view_proto.trace(t);
        typed_array_proto.trace(t);
        throw_type_error.trace(t);
    }
}

impl Trace for GlobalLexical {
    fn trace(&self, t: &mut Tracer) {
        let GlobalLexical { cell, is_const: _ } = self;
        cell.trace(t);
    }
}

impl Trace for Microtask {
    fn trace(&self, t: &mut Tracer) {
        match self {
            Microtask::Reaction { reaction, argument } => {
                reaction.trace(t);
                argument.trace(t);
            }
            // A job closure's captures are `Rooted` (its constructor
            // requires it), so there is nothing to see here.
            Microtask::Job(_) => {}
        }
    }
}

impl Trace for ObjectData {
    fn trace(&self, t: &mut Tracer) {
        if let Some(p) = &self.proto {
            t.obj(*p);
        }
        self.own_trace(t);
        if let Some(privs) = &self.privates {
            for el in privs.values() {
                match el {
                    PrivateElement::Field(v) | PrivateElement::Method(v) => t.value(v),
                    PrivateElement::Accessor { get, set } => {
                        get.trace(t);
                        set.trace(t);
                    }
                }
            }
        }
        self.internal.trace(t);
    }
}

impl Trace for Property {
    #[inline]
    fn trace(&self, t: &mut Tracer) {
        self.kind.trace(t);
    }
}

impl Trace for PropertyKind {
    #[inline]
    fn trace(&self, t: &mut Tracer) {
        match self {
            PropertyKind::Data { value, .. } => t.value(value),
            PropertyKind::Accessor(acc) => {
                acc.get.trace(t);
                acc.set.trace(t);
            }
        }
    }
}

impl Trace for Internal {
    fn trace(&self, t: &mut Tracer) {
        match self {
            Internal::Array(v) => v.trace(t),
            Internal::Map(m) => {
                for (k, v) in m.iter() {
                    t.value(&k.0);
                    t.value(v);
                }
            }
            Internal::Set(s) => {
                for (k, ()) in s.iter() {
                    t.value(&k.0);
                }
            }
            // Weak: keys are not traced, values only through their keys
            // (see `Vm::collect`).
            Internal::WeakMap(_) | Internal::WeakSet(_) => {}
            Internal::TypedArray(ta) => {
                let TypedArrayData {
                    buffer,
                    byte_offset: _,
                    length: _,
                    kind: _,
                    length_tracking: _,
                } = ta;
                t.obj(*buffer);
            }
            Internal::DataView(d) => {
                let DataViewData {
                    buffer,
                    byte_offset: _,
                    byte_length: _,
                    length_tracking: _,
                } = d;
                t.obj(*buffer);
            }
            Internal::Proxy(p) => {
                let ProxyData {
                    target,
                    handler,
                    revoked: _,
                    callable: _,
                } = p;
                t.obj(*target);
                t.obj(*handler);
            }
            Internal::Iterator(it) => {
                let IterState {
                    target,
                    string: _,
                    string_units: _,
                    index: _,
                    kind: _,
                    done: _,
                    cursor: _,
                } = &**it;
                target.trace(t);
            }
            Internal::RegExpStringIterator(st) => {
                let RegExpStringIterData {
                    matcher,
                    string: _,
                    global: _,
                    unicode: _,
                    done: _,
                } = &**st;
                t.value(matcher);
            }
            Internal::IteratorHelper(h) => {
                let IteratorHelperData {
                    iter,
                    next,
                    done: _,
                    running: _,
                    counter: _,
                    kind,
                } = &**h;
                t.value(iter);
                t.value(next);
                match kind {
                    HelperKind::Map(v) | HelperKind::Filter(v) => t.value(v),
                    HelperKind::FlatMap { mapper, inner } => {
                        t.value(mapper);
                        inner.trace(t);
                    }
                    HelperKind::Take(_) | HelperKind::Drop(_) | HelperKind::Wrap => {}
                }
            }
            Internal::ModuleNamespace(ns) => {
                let NamespaceData { exports } = &**ns;
                exports.trace(t);
            }
            Internal::Function(func) => match func {
                FunctionInner::Bytecode(bf) => bf.trace(t),
                FunctionInner::Bound(bound) => {
                    let BoundFunction {
                        target,
                        bound_this,
                        bound_args,
                    } = &**bound;
                    t.obj(*target);
                    t.value(bound_this);
                    bound_args.trace(t);
                }
                // A native closure's captures are `Rooted`: the
                // constructors do not accept a closure that captures a
                // bare handle.
                FunctionInner::Native(nf) => {
                    let NativeFunction {
                        name: _,
                        length: _,
                        func: _,
                        construct: _,
                        kind: _,
                    } = &**nf;
                }
            },
            Internal::Promise(p) => {
                let PromiseData {
                    state,
                    fulfill_reactions,
                    reject_reactions,
                    handled: _,
                    host_id: _,
                } = &**p;
                match state {
                    PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => t.value(v),
                    PromiseState::Pending => {}
                }
                fulfill_reactions.trace(t);
                reject_reactions.trace(t);
            }
            Internal::Generator(g) => {
                let GeneratorData {
                    state,
                    is_async: _,
                    queue,
                } = &**g;
                match state {
                    GeneratorState::SuspendedStart(fr) | GeneratorState::SuspendedYield(fr) => {
                        fr.trace(t);
                    }
                    GeneratorState::Executing | GeneratorState::Completed => {}
                }
                for req in queue {
                    let AsyncGenRequest {
                        kind: _,
                        value,
                        result,
                    } = req;
                    t.value(value);
                    t.obj(*result);
                }
            }
            Internal::Arguments(map) => map.trace(t),
            Internal::Ordinary
            | Internal::Error
            | Internal::Boolean(_)
            | Internal::Number(_)
            | Internal::StringObj(_)
            | Internal::Symbol(_)
            | Internal::Date(_)
            | Internal::ArrayBuffer(_)
            | Internal::BigIntObj(_)
            | Internal::Temporal(_) => {}
        }
    }
}

impl Trace for BytecodeFunction {
    fn trace(&self, t: &mut Tracer) {
        let BytecodeFunction {
            // Compiled code holds no object references the collector must
            // keep alive: an inline cache's holder is re-verified against
            // the receiver's live prototype before it is used.
            proto: _,
            upvalues,
            home_object,
            is_class_ctor: _,
            captured_with,
            captured_priv_env: _,
        } = self;
        upvalues.as_slice().trace(t);
        home_object.trace(t);
        captured_with.trace(t);
    }
}

impl Trace for Reaction {
    fn trace(&self, t: &mut Tracer) {
        match self {
            Reaction::Then {
                handler,
                result_capability,
                is_reject: _,
            } => {
                handler.trace(t);
                t.obj(*result_capability);
            }
            Reaction::AsyncResume {
                frame,
                own_promise,
                is_reject: _,
            } => {
                frame.trace(t);
                t.obj(*own_promise);
            }
        }
    }
}

impl Trace for Completion {
    fn trace(&self, t: &mut Tracer) {
        match self {
            Completion::Return(v) | Completion::Throw(v) => t.value(v),
            Completion::Jump { .. } => {}
        }
    }
}

impl Trace for Frame {
    /// The frame and the callers chained beneath it (`Frame::caller`),
    /// walked in a loop: the chain is as deep as the script's calls.
    fn trace(&self, t: &mut Tracer) {
        let mut frame = self;
        loop {
            frame.trace_own(t);
            match &frame.caller {
                Some(caller) => frame = caller,
                None => break,
            }
        }
    }
}

impl Frame {
    fn trace_own(&self, t: &mut Tracer) {
        let Frame {
            func,
            ip: _,
            stack,
            locals,
            cells,
            this,
            new_target,
            // Try handlers hold stack depths and a private-name scope, no
            // values.
            handlers: _,
            pending_completion,
            finally_parks,
            pending_throw,
            unwind_pos: _,
            pending_return,
            args,
            func_obj,
            dispose_scopes,
            completion,
            enumerators,
            with_scope,
            trace_token: _,
            skip_delegation_throw: _,
            lean: _,
            ret_dst: _,
            // A count: `locals` is traced whole.
            stale: _,
            // Traced by `Frame::trace`, which walks the chain.
            caller: _,
            eval_vars,
            priv_env: _,
        } = self;
        func.trace(t);
        stack.trace(t);
        locals.trace(t);
        cells.trace(t);
        t.value(this);
        t.value(new_target);
        pending_completion.trace(t);
        finally_parks.trace(t);
        pending_throw.trace(t);
        pending_return.trace(t);
        args.trace(t);
        func_obj.trace(t);
        dispose_scopes.trace(t);
        t.value(completion);
        for (_keys, _cursor, target, _guard) in enumerators {
            target.trace(t);
        }
        with_scope.trace(t);
        eval_vars.trace(t);
    }
}

/// `CHIDORI_GC_STRESS=<n>`: every VM created collects every `n` allocations
/// and never reuses a reclaimed slot (see [`Vm::set_gc_stress`]). Read once
/// per thread.
pub(crate) fn stress_interval_from_env() -> Option<usize> {
    thread_local! {
        static STRESS: Option<usize> = std::env::var("CHIDORI_GC_STRESS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0);
    }
    STRESS.with(|s| *s)
}
