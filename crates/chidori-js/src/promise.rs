//! Promises, the microtask queue, async-function driving, and the host-effect
//! boundary (`run_jobs_until_blocked`, host-op registration/resolution).
//!
//! Async functions are driven on the same VM as everything else: calling one runs
//! its frame synchronously until the first `await`, then suspends by attaching the
//! (in-memory) frame to the awaited promise as an `AsyncResume` reaction. When the
//! awaited promise settles, a microtask resumes the frame. No VM state is ever
//! serialized — durability is the journal's job (see `replay.rs`).

use std::cell::RefCell;
use std::rc::Rc;

use crate::value::*;
use crate::vm::*;

impl Vm {
    pub fn new_promise(&self) -> JsObject {
        self.alloc(ObjectData::new(
            Some(self.realm.promise_proto),
            Internal::Promise(Box::new(PromiseData {
                state: PromiseState::Pending,
                fulfill_reactions: Vec::new(),
                reject_reactions: Vec::new(),
                handled: false,
                host_id: None,
            })),
        ))
    }

    pub fn is_native_promise(&self, v: &Value) -> bool {
        matches!(v, Value::Object(o) if matches!(o.borrow().internal, Internal::Promise(_)))
    }

    pub(crate) fn promise_state(&self, p: &JsObject) -> PromiseState {
        match &p.borrow().internal {
            Internal::Promise(pd) => pd.state.clone(),
            _ => PromiseState::Pending,
        }
    }

    /// `PromiseResolve`: return `v` if it is a native promise, else a new promise
    /// resolved with `v`.
    ///
    /// NOTE: this is the *non-observable* shortcut. Use
    /// [`Vm::promise_resolve_intrinsic`] anywhere the spec says
    /// `PromiseResolve(%Promise%, x)` on a script-supplied value — that step
    /// reads `x.constructor`, which a getter can poison.
    pub fn promise_resolve(&mut self, v: Value) -> JsObject {
        if let Value::Object(o) = &v {
            if matches!(o.borrow().internal, Internal::Promise(_)) {
                return *o;
            }
        }
        let p = self.new_promise();
        self.resolve_promise(&p, v);
        p
    }

    /// Whether `Get(o, "constructor")` provably yields the intrinsic
    /// `%Promise%` with no observable side effect: no own `constructor` on the
    /// promise, its `[[Prototype]]` is still `%Promise.prototype%`, and that
    /// prototype's own `constructor` is still the intrinsic data property.
    fn promise_ctor_is_intrinsic(&self, o: &JsObject) -> bool {
        let Some(ctor) = &self.realm.promise_ctor else {
            return false;
        };
        {
            let b = o.borrow();
            if b.own_get(&StrKeyRef("constructor")).is_some() {
                return false;
            }
            match &b.proto {
                Some(p) if p.same(&self.realm.promise_proto) => {}
                _ => return false,
            }
        }
        matches!(
            self.realm.promise_proto.borrow().own_get(&StrKeyRef("constructor")),
            Some(p) if matches!(&p.kind, PropertyKind::Data { value: Value::Object(c), .. } if c.same(ctor))
        )
    }

    /// Whether `%Promise%[@@species]` is still the intrinsic getter (so
    /// `SpeciesConstructor(x, %Promise%)` is `%Promise%` for any `x` whose
    /// `constructor` is `%Promise%`).
    fn promise_species_is_intrinsic(&self) -> bool {
        let (Some(ctor), Some(getter)) =
            (&self.realm.promise_ctor, &self.realm.promise_species_getter)
        else {
            return false;
        };
        let key = PropertyKey::Sym(self.realm.symbol_species.clone());
        matches!(
            ctor.borrow().own_get(&key),
            Some(p) if matches!(&p.kind, PropertyKind::Accessor(acc) if acc.get.is_some_and(|g| g.same(getter)))
        )
    }

    /// `PromiseResolve(%Promise%, v)` with its observable steps: a native
    /// promise whose `constructor` is `%Promise%` passes through unchanged;
    /// anything else is wrapped. Reading `constructor` can throw, which is why
    /// this returns a `Result` (the `Await` of a "broken promise" rejects
    /// rather than silently succeeding).
    pub fn promise_resolve_intrinsic(&mut self, v: Value) -> Result<JsObject, Value> {
        if let Value::Object(o) = &v {
            if matches!(o.borrow().internal, Internal::Promise(_)) {
                if self.promise_ctor_is_intrinsic(o) {
                    return Ok(*o);
                }
                let c = self.get_prop(&v, &PropertyKey::str("constructor"))?;
                let is_intrinsic = matches!(
                    (&c, &self.realm.promise_ctor),
                    (Value::Object(a), Some(b)) if a.same(b)
                );
                if is_intrinsic {
                    return Ok(*o);
                }
            }
        }
        let p = self.new_promise();
        self.resolve_promise(&p, v);
        Ok(p)
    }

    /// The resolve function of a promise: handles thenables/self-resolution.
    pub fn resolve_promise(&mut self, promise: &JsObject, value: Value) {
        // Already settled? ignore.
        if !matches!(self.promise_state(promise), PromiseState::Pending) {
            return;
        }
        // Self resolution.
        if let Value::Object(o) = &value {
            if o.same(promise) {
                let err = self.throw_type("Chaining cycle detected for promise");
                self.reject_promise(promise, err);
                return;
            }
            // `Get(value, "then")` is observable, and an abrupt completion
            // REJECTS the promise (spec PromiseResolveFunctions step 9).
            let then = match self.get_prop(&value, &crate::names::key_then()) {
                Ok(t) => t,
                Err(e) => {
                    self.reject_promise(promise, e);
                    return;
                }
            };
            // Native promise whose `then` is still the intrinsic
            // %Promise.prototype.then%: chain reactions directly (a custom or
            // poisoned `then` must go through the thenable job instead).
            let builtin_then = self
                .realm
                .promise_proto
                .borrow()
                .own_get(&StrKeyRef("then"))
                .and_then(|p| p.value().cloned());
            let is_intrinsic_then = matches!(
                (&then, &builtin_then),
                (Value::Object(a), Some(Value::Object(b))) if a.same(b)
            );
            // …and only when `SpeciesConstructor(value, %Promise%)` is still
            // `%Promise%`: for a SUBCLASS promise the job's `then` call
            // constructs a subclass capability, which script can count.
            if is_intrinsic_then
                && matches!(o.borrow().internal, Internal::Promise(_))
                && self.promise_ctor_is_intrinsic(o)
                && self.promise_species_is_intrinsic()
            {
                let target = *promise;
                let t2 = *promise;
                self.promise_then_internal(
                    o,
                    Reaction::Then {
                        handler: None,
                        result_capability: target,
                        is_reject: false,
                    },
                    Reaction::Then {
                        handler: None,
                        result_capability: t2,
                        is_reject: true,
                    },
                );
                return;
            }
            // Thenable? schedule a job.
            if self.is_callable(&then) {
                let promise2 = crate::gc::Rooted::new(*promise);
                let value2 = crate::gc::Rooted::new(value.clone());
                let then2 = crate::gc::Rooted::new(then.clone());
                self.microtasks
                    .push_back(Microtask::job(move |vm: &mut Vm| {
                        vm.run_thenable_job(&promise2, value2.clone(), then2.clone());
                        Ok(())
                    }));
                return;
            }
        }
        self.fulfill_promise(promise, value);
    }

    fn run_thenable_job(&mut self, promise: &JsObject, thenable: Value, then: Value) {
        // CreateResolvingFunctions: resolve and reject share ONE
        // [[AlreadyResolved]] record, so the first call wins and later ones —
        // including the job's own "then threw" fallback — are no-ops. That is
        // what keeps `then(resolve) { resolve(); throw e; }` from rejecting an
        // already-resolved promise.
        let already = crate::gc::NoGc(Rc::new(RefCell::new(false)));
        let p1 = crate::gc::Rooted::new(*promise);
        let p2 = p1.share();
        let a1 = already.clone();
        let resolve = self.new_native("", 1, move |vm, _this, args| {
            if std::mem::replace(&mut *a1.borrow_mut(), true) {
                return Ok(Value::Undefined);
            }
            let v = args.first().cloned().unwrap_or(Value::Undefined);
            vm.resolve_promise(&p1, v);
            Ok(Value::Undefined)
        });
        let a2 = already.clone();
        let reject = self.new_native("", 1, move |vm, _this, args| {
            if std::mem::replace(&mut *a2.borrow_mut(), true) {
                return Ok(Value::Undefined);
            }
            let v = args.first().cloned().unwrap_or(Value::Undefined);
            vm.reject_promise(&p2, v);
            Ok(Value::Undefined)
        });
        let reject_fn = Value::Object(reject);
        let r = self.call(
            then,
            thenable,
            &[Value::Object(resolve), Value::Object(reject)],
        );
        if let Err(e) = r {
            let _ = self.call(reject_fn, Value::Undefined, &[e]);
        }
    }

    pub fn fulfill_promise(&mut self, promise: &JsObject, value: Value) {
        let reactions = {
            let mut b = promise.borrow_mut();
            if let Internal::Promise(pd) = &mut b.internal {
                if !matches!(pd.state, PromiseState::Pending) {
                    return;
                }
                pd.state = PromiseState::Fulfilled(value.clone());
                pd.reject_reactions.clear();
                std::mem::take(&mut pd.fulfill_reactions)
            } else {
                return;
            }
        };
        for r in reactions {
            self.enqueue_reaction(r, value.clone());
        }
    }

    pub fn reject_promise(&mut self, promise: &JsObject, reason: Value) {
        let (reactions, had_handler) = {
            let mut b = promise.borrow_mut();
            if let Internal::Promise(pd) = &mut b.internal {
                if !matches!(pd.state, PromiseState::Pending) {
                    return;
                }
                pd.state = PromiseState::Rejected(reason.clone());
                pd.fulfill_reactions.clear();
                let had = !pd.reject_reactions.is_empty() || pd.handled;
                (std::mem::take(&mut pd.reject_reactions), had)
            } else {
                return;
            }
        };
        if !had_handler {
            self.unhandled_rejections.push(reason.clone());
        }
        for r in reactions {
            self.enqueue_reaction(r, reason.clone());
        }
    }

    fn enqueue_reaction(&mut self, reaction: Reaction, argument: Value) {
        self.microtasks
            .push_back(Microtask::Reaction { reaction, argument });
    }

    /// Register `on_fulfill`/`on_reject` reactions on `promise`, firing
    /// immediately (as microtasks) if already settled.
    pub fn promise_then_internal(
        &mut self,
        promise: &JsObject,
        on_fulfill: Reaction,
        on_reject: Reaction,
    ) {
        let state = self.promise_state(promise);
        // Mark handled to suppress unhandled-rejection for this promise.
        if let Internal::Promise(pd) = &mut promise.borrow_mut().internal {
            pd.handled = true;
        }
        match state {
            PromiseState::Pending => {
                if let Internal::Promise(pd) = &mut promise.borrow_mut().internal {
                    pd.fulfill_reactions.push(on_fulfill);
                    pd.reject_reactions.push(on_reject);
                }
            }
            PromiseState::Fulfilled(v) => self.enqueue_reaction(on_fulfill, v),
            PromiseState::Rejected(v) => self.enqueue_reaction(on_reject, v),
        }
    }

    /// `Promise.prototype.then`: register handlers and return the dependent
    /// promise.
    pub fn promise_then(&mut self, promise: &JsObject, on_f: Value, on_r: Value) -> JsObject {
        let result = self.new_promise();
        self.promise_then_into(promise, on_f, on_r, result);
        result
    }

    /// `PerformPromiseThen(promise, onFulfilled, onRejected, resultCapability)`
    /// with an EXISTING result promise — used where a capability was created
    /// up front so the algorithm's earlier `IfAbruptRejectPromise` steps had
    /// something to reject.
    pub fn promise_then_into(
        &mut self,
        promise: &JsObject,
        on_f: Value,
        on_r: Value,
        result: JsObject,
    ) {
        let on_fulfill = Reaction::Then {
            handler: if self.is_callable(&on_f) {
                Some(on_f)
            } else {
                None
            },
            result_capability: result,
            is_reject: false,
        };
        let on_reject = Reaction::Then {
            handler: if self.is_callable(&on_r) {
                Some(on_r)
            } else {
                None
            },
            result_capability: result,
            is_reject: true,
        };
        self.promise_then_internal(promise, on_fulfill, on_reject);
    }

    /// A new already-rejected promise.
    pub fn new_rejected(&mut self, reason: Value) -> JsObject {
        let p = self.new_promise();
        self.reject_promise(&p, reason);
        p
    }

    // =====================================================================
    // Async function driving
    // =====================================================================

    pub fn start_async(&mut self, frame: Box<Frame>) -> Value {
        let promise = self.new_promise();
        // The trace token (set by the caller before start_async) rides the frame
        // through every suspend/resume; capture it here for the synchronous
        // first segment's terminal flow.
        let token = frame.trace_token;
        // The body's first segment may collect when the caller allows it
        // (an entry point, or a parked interpreter frame): the result
        // promise is only in this local, so pin it for the run.
        self.gc_temp_roots.push(Value::Object(promise));
        let flow = self.run_frame_gc(frame);
        self.gc_temp_roots.pop();
        self.dispatch_async_flow(flow, promise, token);
        Value::Object(promise)
    }

    fn dispatch_async_flow(&mut self, flow: Flow, own_promise: JsObject, token: Option<u64>) {
        match flow {
            Flow::Return(v) => {
                self.trace_exit(token, false);
                self.resolve_promise(&own_promise, v)
            }
            Flow::Throw(e) => {
                self.trace_exit(token, true);
                self.reject_promise(&own_promise, e)
            }
            Flow::Suspend(s) => match s.kind {
                SuspendKind::Await(awaited) => {
                    self.trace_suspend(token);
                    // Await's `PromiseResolve(%Promise%, v)` is observable: a
                    // poisoned `constructor` getter throws *at the await*, so
                    // the error resumes the frame as a throw.
                    match self.promise_resolve_intrinsic(awaited) {
                        Ok(target) => {
                            let cell = Rc::new(RefCell::new(Some(s.frame)));
                            let on_f = Reaction::AsyncResume {
                                frame: cell.clone(),
                                own_promise,
                                is_reject: false,
                            };
                            let on_r = Reaction::AsyncResume {
                                frame: cell,
                                own_promise,
                                is_reject: true,
                            };
                            self.promise_then_internal(&target, on_f, on_r);
                        }
                        Err(e) => {
                            let flow = self.resume_frame_throw(s.frame, e);
                            self.dispatch_async_flow(flow, own_promise, token);
                        }
                    }
                }
                SuspendKind::Yield(_) | SuspendKind::YieldStar(_) | SuspendKind::GeneratorStart => {
                    // async generators are deferred; treat as immediate resolve.
                    self.resolve_promise(&own_promise, Value::Undefined);
                }
            },
        }
    }

    /// Resume a suspended frame with an injected value (await fulfilled).
    pub fn resume_frame(&mut self, mut frame: Box<Frame>, value: Value) -> Flow {
        frame.stack.push(value);
        self.run_frame(frame)
    }

    /// Resume a suspended frame by raising an injected exception (await rejected).
    pub fn resume_frame_throw(&mut self, mut frame: Box<Frame>, err: Value) -> Flow {
        frame.pending_throw = Some(err);
        self.run_frame(frame)
    }

    /// Resume a suspended generator frame with an injected `return` completion
    /// (`generator.return(v)`), so any `finally` blocks enclosing the suspended
    /// `yield` run before the frame completes.
    pub fn resume_frame_return(&mut self, mut frame: Box<Frame>, value: Value) -> Flow {
        frame.pending_return = Some(value);
        self.run_frame(frame)
    }

    // =====================================================================
    // Microtask draining + host boundary
    // =====================================================================

    /// Drain microtasks to quiescence, then report whether we completed or are
    /// blocked on the earliest-registered pending host op.
    pub fn run_jobs_until_blocked(&mut self) -> RunOutcome {
        // Draining from a quiescent point (the embedder's driver loop) is a
        // collectable entry: each task runs with what it needs pinned, and a
        // due collection also runs between tasks. Draining from inside
        // native code keeps everything blocked.
        let entry = self.gc_block == 0 && self.gc_running_frames == 0;
        if entry {
            self.gc_entry_depth += 1;
        }
        while let Some(task) = self.microtasks.pop_front() {
            self.run_microtask(task);
            if entry && self.gc_due.get() {
                self.maybe_collect_garbage();
            }
        }
        if entry {
            self.gc_entry_depth -= 1;
        }
        // The queue is drained: collect if a collection is due and nothing
        // else is on the Rust stack.
        self.maybe_collect_garbage();
        // The VM is about to sit idle: dead objects a collection left in
        // their slots are not kept across that.
        if self.gc_block == 0 && self.gc_running_frames == 0 && self.gc_entry_depth == 0 {
            self.purge_stale();
        }
        if let Some((id, _)) = self.pending_host.first() {
            return RunOutcome::BlockedOnHost(*id);
        }
        RunOutcome::Completed
    }

    fn run_microtask(&mut self, task: Microtask) {
        match task {
            Microtask::Job(f) => {
                // A Rust closure: its locals are invisible to the collector.
                self.gc_block += 1;
                let _ = f(self);
                self.gc_block -= 1;
            }
            Microtask::Reaction { reaction, argument } => match reaction {
                Reaction::Then {
                    handler,
                    result_capability,
                    is_reject,
                } => {
                    match handler {
                        Some(h) if self.is_callable(&h) => {
                            // The dependent promise lives only in this
                            // local while the handler runs.
                            self.gc_temp_roots.push(Value::Object(result_capability));
                            let r = self.call_entry(h, Value::Undefined, &[argument]);
                            self.gc_temp_roots.pop();
                            match r {
                                Ok(v) => self.resolve_promise(&result_capability, v),
                                Err(e) => self.reject_promise(&result_capability, e),
                            }
                        }
                        _ => {
                            // Passthrough.
                            if is_reject {
                                self.reject_promise(&result_capability, argument);
                            } else {
                                self.resolve_promise(&result_capability, argument);
                            }
                        }
                    }
                }
                Reaction::AsyncResume {
                    frame,
                    own_promise,
                    is_reject,
                } => {
                    let taken = frame.borrow_mut().take();
                    if let Some(fr) = taken {
                        let token = fr.trace_token;
                        self.trace_resume(token);
                        let mut fr = fr;
                        if is_reject {
                            fr.pending_throw = Some(argument);
                        } else {
                            fr.stack.push(argument);
                        }
                        // Resuming an async function is the collectable path
                        // its body runs on after the first `await`: the
                        // frame carries everything but the result promise.
                        self.gc_temp_roots.push(Value::Object(own_promise));
                        let flow = self.run_frame_entry(fr);
                        self.gc_temp_roots.pop();
                        self.dispatch_async_flow(flow, own_promise, token);
                    }
                }
            },
        }
    }

    // ---- host-effect boundary ----

    /// Register a new pending host operation; returns its id and the promise JS
    /// awaits. The runtime resolves it later (live) or replay supplies the result.
    pub fn register_host_op(&mut self) -> (u64, JsObject) {
        let id = self.next_host_id;
        self.next_host_id += 1;
        let p = self.new_promise();
        if let Internal::Promise(pd) = &mut p.borrow_mut().internal {
            pd.host_id = Some(id);
            pd.handled = true;
        }
        self.pending_host.insert(id, p);
        (id, p)
    }

    pub fn resolve_host_op(&mut self, id: u64, value: Value) {
        if let Some(p) = self.pending_host.shift_remove(&id) {
            self.resolve_promise(&p, value);
        }
    }

    pub fn reject_host_op(&mut self, id: u64, error: Value) {
        if let Some(p) = self.pending_host.shift_remove(&id) {
            self.reject_promise(&p, error);
        }
    }

    pub fn has_pending_host(&self) -> bool {
        !self.pending_host.is_empty()
    }
}
