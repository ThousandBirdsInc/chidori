//! chidori-js — a pure-Rust JavaScript engine with deterministic-replay durable
//! execution. No C, no `boa_engine` dependency. The front end is `oxc` (parser +
//! AST); everything below — bytecode compiler, VM, object model, GC, builtins,
//! microtask scheduler, and the replay runtime — is implemented here.
//!
//! See `docs/architecture.md` and `docs/conformance.md` for the engine design
//! and Test262 conformance status.

// The engine is the sandbox: memory safety is a security property here, not a
// style preference (docs/sandbox-model.md). Enforce the zero-`unsafe` claim at
// compile time rather than by convention.
//
// The ONE exception is the opt-in `jit` feature (docs/cranelift-jit.md): a
// native-code tier cannot exist without calling through a synthesized
// function pointer, so that build drops to `deny(unsafe_code)` and `jit.rs`
// carries the crate's only `unsafe` blocks, each `#[expect]`-scoped and
// commented: the fn-pointer transmutes and the call through them, the
// executable-memory free on drop, the element shims' reconstruction of the
// caller-owned activation tables, and the one-time `Value` layout
// self-check. Every default build — the library, the CLI, wasm — keeps the
// hard `forbid`.
#![cfg_attr(not(feature = "jit"), forbid(unsafe_code))]
#![cfg_attr(feature = "jit", deny(unsafe_code))]

pub mod builtins;
pub mod bytecode;
pub mod codecache;
pub mod compiler;
pub mod convert;
pub mod dom;
pub mod exec;
pub mod fuse;
pub mod fxhash;
pub mod gc;
pub mod generator;
pub mod host;
pub mod hugepage_malloc;
mod ic;
pub mod image;
pub mod inline;
pub mod iter;
/// Cranelift baseline JIT for the typed kernel tier; present only under the
/// opt-in `jit` feature (see docs/cranelift-jit.md and the lint note above).
#[cfg(feature = "jit")]
pub mod jit;
#[cfg(feature = "jit")]
pub(crate) mod jit_ty;
pub mod journal;
pub mod kernel;
pub mod localize;
pub mod module;
pub mod names;
#[cfg(feature = "native")]
pub mod native;
/// Phase-0 opcode-frequency instrumentation; present only under the
/// `op-histogram` feature (see `docs/interpreter-optimization.md`).
#[cfg(feature = "op-histogram")]
pub mod opstats;
pub mod promise;
pub mod proxy;
pub mod realm;
pub mod reg;
pub mod regexp;
/// Dynamic register-op frequency instrumentation; present only with the
/// `reg-histogram` feature.
#[cfg(feature = "reg-histogram")]
pub mod regstats;
pub mod replay;
pub mod shape;
pub mod threads;
pub mod trace;
pub mod typed_array;
mod unicode_tables;
pub mod value;
pub mod vm;
pub mod wtf8;

pub use trace::{TraceEnter, TraceObserver};
pub use value::Value;
pub use vm::{RunOutcome, Vm};

/// A handle bundling a VM and the top-level compiled script. This is the unit the
/// replay runtime and the `SnapshotCapableJsEngine` adapter build on.
pub struct Engine {
    pub vm: Vm,
    /// The global `chidori` host object, captured by `install_chidori_effects`.
    /// Passed as the entrypoint's second argument so agents written for the
    /// QuickJS convention — `agent(input, chidori)` — receive it as a parameter,
    /// in addition to it being reachable as a global.
    chidori: Option<gc::Rooted<Value>>,
    /// Compile options applied to every module this engine loads (ambient
    /// import specifiers; a forced source language).
    pub module_options: compiler::ModuleOptions,
    /// Picks a module's source language from its registry key when
    /// `module_options.lang` is unset. `None` uses the key's file extension
    /// (`.ts`/`.tsx` are TypeScript; anything unrecognized is JavaScript).
    pub module_lang: Option<fn(&str) -> compiler::SourceLang>,
}

impl Default for Engine {
    fn default() -> Self {
        Engine::new()
    }
}

/// Where the retained entry promise lives on the global object. A VM image
/// roots from the heap, so a suspended run's continuation has to be reachable
/// from an object the image carries; the global is a baseline object, and a
/// property added to it rides along as an overlay.
/// Where the `run(handler)` registrar stores the entrypoint (see
/// [`Engine::install_entrypoint`]). Rooted: the handler stays alive, and
/// traced, for as long as the slot does.
pub type EntrySlot = gc::Rooted<std::cell::RefCell<Option<Value>>>;

pub const ENTRY_PROMISE_GLOBAL: &str = "__chidori_entry_promise";

/// A compiled, resolved module graph: the registry to evaluate, plus the entry
/// module's record and its top-level binding indices (where the entrypoint
/// export lives).
type LinkedEntryGraph = (
    module::ModuleRegistry,
    std::rc::Rc<std::cell::RefCell<module::ModuleRecord>>,
    std::collections::HashMap<String, u32>,
);

/// How far [`Engine::run_entrypoint_graph_suspendable`] / [`Engine::finish_entry`]
/// got.
#[derive(Debug, Clone)]
pub enum EntryOutcome {
    Settled(serde_json::Value),
    /// The entry promise is still pending with a parked host effect behind it
    /// ([`Vm::effect_suspend`]). Nothing is mid-step, so this is the point at
    /// which a VM image can be taken.
    Suspended,
}

impl Engine {
    pub fn new() -> Engine {
        Engine {
            vm: Vm::new(),
            chidori: None,
            module_options: compiler::ModuleOptions::default(),
            module_lang: None,
        }
    }

    /// The compile options for the module registered under `key`: the
    /// engine's [`Engine::module_options`], with the language chosen by
    /// [`Engine::module_lang`] when the embedder installed one.
    fn module_options_for(&self, key: &str) -> compiler::ModuleOptions {
        let mut options = self.module_options.clone();
        if let (None, Some(lang_of)) = (options.lang, self.module_lang) {
            options.lang = Some(lang_of(key));
        }
        options
    }

    /// Compile and run a script written in `lang` — TypeScript and JSX
    /// execute directly (see [`compiler::SourceLang`]); there is no
    /// transpile step.
    pub fn eval_lang(&mut self, src: &str, lang: compiler::SourceLang) -> Result<Value, String> {
        let proto = compiler::compile_script_lang(src, lang)?;
        let func = self.vm.make_closure(std::rc::Rc::new(proto), Vec::new());
        let result = self
            .vm
            .call_entry(Value::Object(func), Value::Undefined, &[])
            .map_err(|e| self.vm.error_to_string(&e))?;
        let _ = self.vm.run_jobs_until_blocked();
        Ok(result)
    }

    /// Compile and run TypeScript source as a script. Shorthand for
    /// [`Engine::eval_lang`] with [`compiler::SourceLang::Ts`].
    pub fn eval_ts(&mut self, src: &str) -> Result<Value, String> {
        self.eval_lang(src, compiler::SourceLang::Ts)
    }

    /// Compile and run a script to completion (draining microtasks), returning
    /// the completion value. Errors are returned as their string form.
    pub fn eval(&mut self, src: &str) -> Result<Value, String> {
        let proto = compiler::compile_script(src)?;
        let func = self.vm.make_closure(std::rc::Rc::new(proto), Vec::new());
        let result = self
            .vm
            .call_entry(Value::Object(func), Value::Undefined, &[])
            .map_err(|e| self.vm.error_to_string(&e))?;
        // Drain microtasks (promise reactions scheduled by the script).
        let _ = self.vm.run_jobs_until_blocked();
        Ok(result)
    }

    /// As [`Engine::eval`], but compiling through the thread-local
    /// source→proto cache (`compiler::compile_script_cached`). Use for scripts
    /// evaluated verbatim on every fresh engine — the runtime's prelude/helper
    /// scripts — so their parse+lower cost is paid once per thread instead of
    /// once per engine. Execution (which must run to populate the new realm)
    /// is unchanged; only the compile step is memoized.
    pub fn eval_cached(&mut self, src: &str) -> Result<Value, String> {
        let proto = compiler::compile_script_cached(src)?;
        let func = self.vm.make_closure(proto, Vec::new());
        let result = self
            .vm
            .call_entry(Value::Object(func), Value::Undefined, &[])
            .map_err(|e| self.vm.error_to_string(&e))?;
        let _ = self.vm.run_jobs_until_blocked();
        Ok(result)
    }

    /// As [`Engine::eval`], keeping the compiled script in `cache_dir` so a
    /// later process loads it instead of compiling
    /// ([`codecache::compile_script_on_disk`]).
    pub fn eval_with_code_cache(
        &mut self,
        src: &str,
        cache_dir: &std::path::Path,
    ) -> Result<Value, String> {
        let proto = codecache::compile_script_on_disk(src, cache_dir)?;
        let func = self.vm.make_closure(proto, Vec::new());
        let result = self
            .vm
            .call_entry(Value::Object(func), Value::Undefined, &[])
            .map_err(|e| self.vm.error_to_string(&e))?;
        let _ = self.vm.run_jobs_until_blocked();
        Ok(result)
    }

    /// Console output collected so far.
    pub fn console(&self) -> &[String] {
        &self.vm.console_log
    }

    /// Install a deterministic virtual DOM (`document` / `window` globals) into
    /// this engine and return the handle the embedder drives — drain mutations to
    /// render, dispatch events to interact, render to HTML to assert/visualize.
    /// See [`crate::dom`] for the design (DOM-behind-the-host-boundary).
    pub fn install_dom(&mut self) -> dom::DomHandle {
        dom::install(&mut self.vm)
    }

    /// Install a global `chidori` host object whose methods forward to
    /// `dispatch` as `(effect_name, json_args) -> json_result`. The durable
    /// host (in the main crate) routes those through its own call log + OTEL, so
    /// host-effect durability and the host-call span tree are unchanged while
    /// this engine runs the JS and emits JS-level trace spans. Unknown effects
    /// should be surfaced as `Err` by the dispatcher; they become a thrown JS
    /// error here.
    pub fn install_chidori_effects(
        &mut self,
        dispatch: std::rc::Rc<
            dyn Fn(&str, &serde_json::Value) -> Result<serde_json::Value, String>,
        >,
    ) {
        let chidori = self.vm.new_object();
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "log", 2, move |vm, _t, args| {
                let msg = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                // Forward the structured fields object too — the host side
                // (`host_core::execute_log`) has always accepted it, but the
                // binding used to drop everything past the message, silently
                // losing every `chidori.log(msg, {...})` payload.
                let fields = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let payload = if fields.is_null() {
                    serde_json::json!({ "message": msg })
                } else {
                    serde_json::json!({ "message": msg, "fields": fields })
                };
                forward_effect(vm, &d, "log", payload)
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "tool", 2, move |vm, _t, args| {
                let name = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let kwargs = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "tool",
                    serde_json::json!({ "name": name, "kwargs": kwargs }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "prompt", 2, move |vm, _t, args| {
                let text = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "prompt",
                    serde_json::json!({ "text": text, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "input", 2, move |vm, _t, args| {
                let prompt = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "input",
                    serde_json::json!({ "prompt": prompt, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        // chidori.signal(name | names[], opts) — a single listen verb: a
        // string listens for one name, an array is the fan-in form (routed to
        // the signal_any host effect, whose recorded result's `name` says
        // which fired).
        self.vm
            .define_method(&chidori, "signal", 2, move |vm, _t, args| {
                let name = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                if name.is_array() {
                    return forward_effect(
                        vm,
                        &d,
                        "signal_any",
                        serde_json::json!({ "names": name, "opts": opts }),
                    );
                }
                forward_effect(
                    vm,
                    &d,
                    "signal",
                    serde_json::json!({ "name": name, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "pollSignal", 1, move |vm, _t, args| {
                let name = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(vm, &d, "poll_signal", serde_json::json!({ "name": name }))
            });
        let d = crate::gc::NoGc(dispatch.clone());
        // chidori.step(name, fn) — durable value checkpoint. Unlike the other
        // effects, the second argument is a JS callback, which cannot cross the
        // JSON dispatch boundary; instead the binding drives a two-call
        // protocol: probe the journal (`step_begin`), run the callback
        // synchronously only on a miss, then record its outcome (`step_end`).
        // On replay the probe returns the recorded value (or re-throws the
        // recorded error) and the callback never runs — that is the point: it
        // bounds resume cost for expensive deterministic compute. Results are
        // JSON round-tripped on the live path too, so live and replayed runs
        // observe byte-identical values.
        self.vm
            .define_method(&chidori, "step", 2, move |vm, _t, args| {
                let name = match args.first() {
                    Some(Value::String(s)) => s.as_str().to_string(),
                    _ => {
                        return Err(vm.make_error(
                            crate::vm::ErrorKind::Type,
                            "chidori.step requires a string name as its first argument",
                        ))
                    }
                };
                let f = args.get(1).cloned().unwrap_or(Value::Undefined);
                if !vm.is_callable(&f) {
                    return Err(vm.make_error(
                        crate::vm::ErrorKind::Type,
                        "chidori.step requires a callback as its second argument",
                    ));
                }
                let begin = match d("step_begin", &serde_json::json!({ "name": name })) {
                    Ok(j) => j,
                    Err(e) => return Err(vm.make_error(crate::vm::ErrorKind::Error, &e)),
                };
                if begin
                    .get("cached")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    if let Some(err) = begin.get("error").and_then(serde_json::Value::as_str) {
                        return Err(vm.make_error(crate::vm::ErrorKind::Error, err));
                    }
                    let value = begin.get("value").unwrap_or(&serde_json::Value::Null);
                    return Ok(vm.json_to_value(value));
                }
                match vm.call(f, Value::Undefined, &[]) {
                    Ok(v) => {
                        let is_promise = matches!(
                            &v,
                            Value::Object(o) if matches!(
                                o.borrow().internal,
                                crate::value::Internal::Promise(_)
                            )
                        );
                        if is_promise {
                            let msg = "chidori.step callback must return synchronously \
                                       (got a Promise): step bodies are pure compute — run \
                                       host effects outside the step and pass results in";
                            let _ = d(
                                "step_end",
                                &serde_json::json!({ "name": name, "error": msg }),
                            );
                            return Err(vm.make_error(crate::vm::ErrorKind::Type, msg));
                        }
                        let j = vm.value_to_json(&v);
                        match d("step_end", &serde_json::json!({ "name": name, "value": j })) {
                            Ok(rj) => Ok(vm.json_to_value(&rj)),
                            Err(e) => Err(vm.make_error(crate::vm::ErrorKind::Error, &e)),
                        }
                    }
                    Err(e) => {
                        let msg = vm.error_to_string(&e);
                        let _ = d(
                            "step_end",
                            &serde_json::json!({ "name": name, "error": msg }),
                        );
                        // Rebuild from the recorded message (instead of
                        // re-throwing `e`) so the live throw matches the
                        // replayed one exactly.
                        Err(vm.make_error(crate::vm::ErrorKind::Error, &msg))
                    }
                }
            });
        // The two internal halves of `chidori.memo(name, fn)` — the
        // ASYNC-capable durable value checkpoint. `memo`'s callback may await
        // and perform host effects, so the awaiting itself must happen in JS:
        // the `chidori.memo` wrapper (installed by the runtime's helper
        // script) calls `__memoBegin` (journal probe; a hit carries the
        // recorded value/error and the host absorbs the recorded subtree),
        // runs the callback only on a miss, then reports the settled outcome
        // through `__memoEnd`, which records one `memo` CallRecord at the
        // reserved seq.
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "__memoBegin", 1, move |vm, _t, args| {
                let name = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                match d("memo_begin", &serde_json::json!({ "name": name })) {
                    Ok(j) => Ok(vm.json_to_value(&j)),
                    Err(e) => Err(vm.make_error(crate::vm::ErrorKind::Error, &e)),
                }
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "__memoEnd", 1, move |vm, _t, args| {
                let payload = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                match d("memo_end", &payload) {
                    Ok(j) => Ok(vm.json_to_value(&j)),
                    Err(e) => Err(vm.make_error(crate::vm::ErrorKind::Error, &e)),
                }
            });
        let d = crate::gc::NoGc(dispatch.clone());
        // chidori.mark(label, data) — a labelled trace marker in the call log.
        // (Named `mark`, not `checkpoint`: the durable value checkpoint is
        // `chidori.step`, and `checkpoint.json` is the run's call log — this
        // is neither, just an annotation.)
        self.vm
            .define_method(&chidori, "mark", 2, move |vm, _t, args| {
                let label = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let data = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "mark",
                    serde_json::json!({ "label": label, "data": data }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm.define_method(&chidori, "memory", 4, move |vm, _t, args| {
            let action = args.first().map(|v| vm.to_string_lossy(v)).unwrap_or_default();
            let key = args.get(1).map(|v| vm.value_to_json(v)).unwrap_or(serde_json::Value::Null);
            let value = args.get(2).map(|v| vm.value_to_json(v)).unwrap_or(serde_json::Value::Null);
            let opts = args.get(3).map(|v| vm.value_to_json(v)).unwrap_or(serde_json::Value::Null);
            forward_effect(vm, &d, "memory", serde_json::json!({ "action": action, "key": key, "value": value, "opts": opts }))
        });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "template", 3, move |vm, _t, args| {
                let template = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let vars = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "template",
                    serde_json::json!({ "template": template, "vars": vars }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        // The captured networking host op. There is no public `chidori.http`:
        // the base networking surface the runtime installs — `globalThis.fetch`
        // (+ `Headers`/`Request`/`Response`) and the `node:http`/`node:https`
        // client shims — all route through this internal global, so every
        // network call (including ones made deep inside a dependency) inherits
        // the same policy enforcement, approval-pause, and record/replay. It is
        // a global rather than a method on `chidori` so those polyfills and shims
        // can reach it without the host object in scope.
        let http_global = self.vm.realm.global;
        self.vm
            .define_method(&http_global, "__chidori_http", 2, move |vm, _t, args| {
                let arg0 = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let arg1 = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "http",
                    serde_json::json!({ "arg0": arg0, "arg1": arg1 }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "callAgent", 2, move |vm, _t, args| {
                let path = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let input = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "callAgent",
                    serde_json::json!({ "path": path, "input": input }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "branch", 2, move |vm, _t, args| {
                let variants = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let options = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "branch",
                    serde_json::json!({ "variants": variants, "options": options }),
                )
            });
        // chidori.actors.<method> — supervised actor sub-runs + message
        // passing (`docs/actors.md`). Each method forwards its effect to the
        // durable host, which owns spawning, mailboxes, supervision trees,
        // and record/replay. The runtime's helper script wraps `spawn` and
        // `lookup` results into actor handles (`.send()`/`.join()`/...);
        // these natives return the raw durable JSON.
        let actors = self.vm.new_object();
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&actors, "spawn", 3, move |vm, _t, args| {
                let source = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let input = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let options = args
                    .get(2)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "spawn_actor",
                    serde_json::json!({ "source": source, "input": input, "options": options }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&actors, "send", 3, move |vm, _t, args| {
                let to = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let name = args
                    .get(1)
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let payload = args
                    .get(2)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "send_actor",
                    serde_json::json!({ "to": to, "name": name, "payload": payload }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&actors, "join", 2, move |vm, _t, args| {
                let pid = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "join_actor",
                    serde_json::json!({ "pid": pid, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&actors, "stop", 2, move |vm, _t, args| {
                let pid = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "stop_actor",
                    serde_json::json!({ "pid": pid, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&actors, "status", 1, move |vm, _t, args| {
                let pid = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                forward_effect(vm, &d, "actor_status", serde_json::json!({ "pid": pid }))
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&actors, "lookup", 1, move |vm, _t, args| {
                let name = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                forward_effect(vm, &d, "whereis", serde_json::json!({ "name": name }))
            });
        self.vm
            .define_value(&chidori, "actors", Value::Object(actors));
        // chidori.compensation.register(name, agent, input?) — saga-style
        // compensation: durably register an inverse action (an agent module +
        // its input) to be run, newest-first, if this run is rolled back after
        // a cancel or failure. Registration is one durable record; the
        // compensations themselves execute only under an explicit rollback
        // (they are void on successful completion).
        let compensation = self.vm.new_object();
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&compensation, "register", 3, move |vm, _t, args| {
                let name = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let agent = args
                    .get(1)
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let input = args
                    .get(2)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "compensation",
                    serde_json::json!({ "name": name, "agent": agent, "input": input }),
                )
            });
        self.vm
            .define_value(&chidori, "compensation", Value::Object(compensation));
        // chidori.agents.<method> — detached, durable, addressable agent
        // processes. Unlike actors (in-run, fold-at-join), a detached agent is
        // its own durable run with a registered name, a durable mailbox, and a
        // hibernate/wake lifecycle owned by the process-global supervisor. The
        // natives return the raw durable JSON; the helper script wraps spawn/
        // lookup results into handles.
        let agents = self.vm.new_object();
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&agents, "spawn", 3, move |vm, _t, args| {
                let source = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let input = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let options = args
                    .get(2)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "spawn_agent",
                    serde_json::json!({ "source": source, "input": input, "options": options }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&agents, "send", 3, move |vm, _t, args| {
                let to = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let name = args
                    .get(1)
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let payload = args
                    .get(2)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "send_agent",
                    serde_json::json!({ "to": to, "name": name, "payload": payload }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&agents, "join", 2, move |vm, _t, args| {
                let to = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "join_agent",
                    serde_json::json!({ "to": to, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&agents, "stop", 2, move |vm, _t, args| {
                let to = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "stop_agent",
                    serde_json::json!({ "to": to, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&agents, "status", 1, move |vm, _t, args| {
                let to = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                forward_effect(vm, &d, "agent_status", serde_json::json!({ "to": to }))
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&agents, "lookup", 1, move |vm, _t, args| {
                let name = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                forward_effect(vm, &d, "lookup_agent", serde_json::json!({ "name": name }))
            });
        self.vm
            .define_value(&chidori, "agents", Value::Object(agents));
        // chidori.alarm(ms) — a durable timer: the run (or detached agent)
        // hibernates and is woken at the deadline, surviving process
        // restarts. Lowered onto the durable signal machinery host-side.
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "alarm", 1, move |vm, _t, args| {
                let ms = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(vm, &d, "alarm", serde_json::json!({ "ms": ms }))
            });
        // chidori.receive stays top-level: it is the general listen verb for
        // both the run (parent-addressed messages) and actor code.
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "receive", 2, move |vm, _t, args| {
                let names = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "receive",
                    serde_json::json!({ "names": names, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "execJs", 2, move |vm, _t, args| {
                let source = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "execJs",
                    serde_json::json!({ "source": source, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "execPython", 2, move |vm, _t, args| {
                let source = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "execPython",
                    serde_json::json!({ "source": source, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&chidori, "execWasm", 2, move |vm, _t, args| {
                let source = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "execWasm",
                    serde_json::json!({ "source": source, "opts": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        // Synchronous, pure digest of a context segment chain — backs the JS
        // SDK's `Context.digest()`. Unlike the async-shaped effects above it
        // returns its value inline; the dispatcher computes a deterministic
        // hash and records nothing.
        self.vm
            .define_method(&chidori, "__contextDigest", 2, move |vm, _t, args| {
                let segments = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                let opts = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "contextDigest",
                    serde_json::json!({ "segments": segments, "opts": opts }),
                )
            });
        // chidori.workspace.<action>(...) — a nested object whose methods all
        // forward the "workspace" effect tagged with their action.
        let workspace = self.vm.new_object();
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&workspace, "list", 1, move |vm, _t, args| {
                let opts = args
                    .first()
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "workspace",
                    serde_json::json!({ "action": "list", "args": opts }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&workspace, "read", 1, move |vm, _t, args| {
                let path = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                forward_effect(
                    vm,
                    &d,
                    "workspace",
                    serde_json::json!({ "action": "read", "args": { "path": path } }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm.define_method(&workspace, "write", 3, move |vm, _t, args| {
            let path = args.first().map(|v| vm.to_string_lossy(v)).unwrap_or_default();
            let content = args.get(1).map(|v| vm.to_string_lossy(v)).unwrap_or_default();
            let options = args.get(2).map(|v| vm.value_to_json(v)).unwrap_or(serde_json::Value::Null);
            forward_effect(vm, &d, "workspace", serde_json::json!({ "action": "write", "args": { "path": path, "content": content, "options": options } }))
        });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm.define_method(&workspace, "delete", 2, move |vm, _t, args| {
            let path = args.first().map(|v| vm.to_string_lossy(v)).unwrap_or_default();
            let reason = args.get(1).map(|v| vm.to_string_lossy(v));
            forward_effect(vm, &d, "workspace", serde_json::json!({ "action": "delete", "args": { "path": path, "reason": reason } }))
        });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm.define_method(&workspace, "remove", 2, move |vm, _t, args| {
            let path = args.first().map(|v| vm.to_string_lossy(v)).unwrap_or_default();
            let reason = args.get(1).map(|v| vm.to_string_lossy(v));
            forward_effect(vm, &d, "workspace", serde_json::json!({ "action": "remove", "args": { "path": path, "reason": reason } }))
        });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&workspace, "manifest", 0, move |vm, _t, _args| {
                forward_effect(
                    vm,
                    &d,
                    "workspace",
                    serde_json::json!({ "action": "manifest", "args": {} }),
                )
            });
        self.vm
            .define_value(&chidori, "workspace", Value::Object(workspace));
        // chidori.appData.{write,query}(sql, params?) — the generative-UI
        // agent-run write tool. Each method forwards the "app_data" effect
        // tagged with its action; the host performs the write through the
        // host boundary (the guest never holds a DB credential) and journals
        // it. `params` are bound server-side ($1,$2,…), never string-concatted.
        let app_data = self.vm.new_object();
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&app_data, "write", 2, move |vm, _t, args| {
                let sql = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let params = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "app_data",
                    serde_json::json!({ "action": "write", "sql": sql, "params": params }),
                )
            });
        let d = crate::gc::NoGc(dispatch.clone());
        self.vm
            .define_method(&app_data, "query", 2, move |vm, _t, args| {
                let sql = args
                    .first()
                    .map(|v| vm.to_string_lossy(v))
                    .unwrap_or_default();
                let params = args
                    .get(1)
                    .map(|v| vm.value_to_json(v))
                    .unwrap_or(serde_json::Value::Null);
                forward_effect(
                    vm,
                    &d,
                    "app_data",
                    serde_json::json!({ "action": "query", "sql": sql, "params": params }),
                )
            });
        self.vm
            .define_value(&chidori, "appData", Value::Object(app_data));
        let global = self.vm.realm.global;
        self.vm
            .define_value(&global, "chidori", Value::Object(chidori));
        // Keep a handle so the entrypoint can be invoked as `agent(input, chidori)`.
        self.chidori = Some(gc::Rooted::new(Value::Object(chidori)));
    }

    /// Install synchronous `__chidori_*`-style native globals backed by
    /// `dispatch`. Unlike [`Engine::install_chidori_effects`] (whose host effects
    /// are async and return promises), each function installed here returns its
    /// result *synchronously* — the `node:` builtin shims (crypto hashing/HMAC,
    /// captured randomness, the VFS) call these inline and use the value
    /// immediately. Each call forwards `(name, [args...])` to `dispatch`; the
    /// JSON result becomes the return value, and an `Err` becomes a thrown JS
    /// `Error` (matching the QuickJS path). `names` pairs each global function
    /// name with its declared arity.
    pub fn install_sync_natives(
        &mut self,
        names: &[(&'static str, u32)],
        dispatch: std::rc::Rc<
            dyn Fn(&str, &serde_json::Value) -> Result<serde_json::Value, String>,
        >,
    ) {
        let global = self.vm.realm.global;
        for &(name, arity) in names {
            let d = crate::gc::NoGc(dispatch.clone());
            self.vm
                .define_method(&global, name, arity, move |vm, _t, args| {
                    let json_args = serde_json::Value::Array(
                        args.iter().map(|v| vm.value_to_json(v)).collect(),
                    );
                    match d(name, &json_args) {
                        Ok(j) => Ok(vm.json_to_value(&j)),
                        Err(e) => Err(vm.make_error(crate::vm::ErrorKind::Error, &e)),
                    }
                });
        }
    }

    /// Install the `run(handler)` entrypoint registrar as a global. Call before
    /// evaluating an agent module; whatever the module passes to `run(...)` lands
    /// in the returned slot.
    pub fn install_entrypoint(&mut self) -> EntrySlot {
        let slot: EntrySlot = gc::Rooted::new(std::cell::RefCell::new(None));
        let captured = slot.share();
        let global = self.vm.realm.global;
        self.vm
            .define_method(&global, "run", 1, move |_vm, _t, args| {
                *captured.borrow_mut() = args.first().cloned();
                Ok(Value::Undefined)
            });
        slot
    }

    /// Compile `src` as an ES module and evaluate it — so a top-level
    /// `run(handler)` registers the entrypoint into `slot` — then call the
    /// entrypoint with `input` and return the settled result (awaiting a
    /// returned promise). Falls back to a named export (`fallback_export`, e.g.
    /// `agent` for agents or `run` for tools) when `run(...)` wasn't called.
    /// Single-file only — a module with (non-stripped) imports is rejected.
    pub fn run_entrypoint(
        &mut self,
        src: &str,
        input: &serde_json::Value,
        slot: &EntrySlot,
        fallback_export: &str,
    ) -> Result<serde_json::Value, String> {
        let compiled = compiler::compile_module_with(src, None, &self.module_options)?;
        if !compiled.requested.is_empty() {
            return Err("module imports are not supported in single-file entrypoints".to_string());
        }
        let cell_of_name = compiled.cell_of_name.clone();
        let rec = std::rc::Rc::new(std::cell::RefCell::new(module::ModuleRecord::new(compiled)));
        let entry = "<entry>";
        let mut registry = module::ModuleRegistry::default();
        registry.modules.insert(entry.to_string(), rec.clone());
        self.vm
            .run_module_graph(&registry, entry)
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        // Entrypoint: whatever `run(...)` captured, else the named export.
        let handler = slot.borrow().clone().or_else(|| {
            cell_of_name
                .get(fallback_export)
                .map(|idx| rec.borrow().cells[*idx as usize].borrow().clone())
        });
        let handler = handler.ok_or_else(|| {
            format!("module did not call run(...) and has no `{fallback_export}` export")
        })?;
        let arg = self.vm.json_to_value(input);
        let chidori = self
            .chidori
            .as_ref()
            .map_or(Value::Undefined, |c| (**c).clone());
        let ret = self
            .vm
            .call_entry(handler, Value::Undefined, &[arg, chidori])
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        let settled = self
            .vm
            .settle(ret)
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        Ok(self.vm.value_to_json(&settled))
    }

    /// Like [`run_entrypoint`], but resolves a multi-file module graph. `entry_key`
    /// is the entry module's registry key (e.g. its canonical path) and `entry_src`
    /// its source (JavaScript or TypeScript). Each transitively-requested specifier is
    /// resolved by the host `load` callback, which maps `(specifier, importer_key)`
    /// to `(resolved_key, source)` — keeping filesystem resolution in the
    /// host while this engine handles ES module linking/evaluation.
    pub fn run_entrypoint_graph(
        &mut self,
        entry_key: &str,
        entry_src: &str,
        input: &serde_json::Value,
        slot: &EntrySlot,
        fallback_export: &str,
        load: &mut dyn FnMut(&str, &str) -> Result<(String, String), String>,
    ) -> Result<serde_json::Value, String> {
        let (registry, entry_rec, cell_of_name) =
            self.compile_entry_graph(entry_key, entry_src, load)?;
        self.vm
            .run_module_graph(&registry, entry_key)
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        let handler = self.entry_handler(&entry_rec, &cell_of_name, slot, fallback_export)?;
        let ret = self.call_entry(handler, input)?;
        let settled = self
            .vm
            .settle(ret)
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        Ok(self.vm.value_to_json(&settled))
    }

    /// As [`Engine::run_entrypoint_graph`], but for embedders whose host
    /// effects can *suspend* (see [`Vm::effect_suspend`]): a still-pending
    /// entry is reported as [`EntryOutcome::Suspended`] rather than the
    /// "did not settle" error, and the entry promise is retained on the global
    /// under [`ENTRY_PROMISE_GLOBAL`] so a restored VM can find the
    /// continuation again. When a VM image baseline is marked, every compiled
    /// module is also registered as an image compilation unit, in graph order —
    /// [`Engine::prepare_image_units`] is the restoring half and must see the
    /// same graph.
    pub fn run_entrypoint_graph_suspendable(
        &mut self,
        entry_key: &str,
        entry_src: &str,
        input: &serde_json::Value,
        slot: &EntrySlot,
        fallback_export: &str,
        load: &mut dyn FnMut(&str, &str) -> Result<(String, String), String>,
    ) -> Result<EntryOutcome, String> {
        let (registry, entry_rec, cell_of_name) =
            self.compile_entry_graph(entry_key, entry_src, load)?;
        self.vm
            .run_module_graph(&registry, entry_key)
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        let handler = self.entry_handler(&entry_rec, &cell_of_name, slot, fallback_export)?;
        let ret = self.call_entry(handler, input)?;
        // The entry promise is the only handle on the continuation, and a VM
        // image roots from the *heap*, not from Rust locals — so park it on the
        // global (a baseline object, restored as an overlay) before draining.
        let global = self.vm.realm.global;
        self.vm.define_value(&global, ENTRY_PROMISE_GLOBAL, ret);
        self.finish_entry()
    }

    /// Compile the module graph rooted at `entry_src` and register each module
    /// as a VM-image compilation unit WITHOUT evaluating anything — the
    /// restoring half of [`Engine::run_entrypoint_graph_suspendable`]. The keys
    /// and their order must match the imaging side, which they do by
    /// construction: the same graph walked the same way.
    pub fn prepare_image_units(
        &mut self,
        entry_key: &str,
        entry_src: &str,
        load: &mut dyn FnMut(&str, &str) -> Result<(String, String), String>,
    ) -> Result<(), String> {
        self.compile_entry_graph(entry_key, entry_src, load)?;
        Ok(())
    }

    /// Drain microtasks and report where the retained entry promise (see
    /// [`ENTRY_PROMISE_GLOBAL`]) got to: settled with its JSON value, or still
    /// suspended on a parked host effect. This is what a restored VM calls
    /// after resolving the op it was parked on.
    pub fn finish_entry(&mut self) -> Result<EntryOutcome, String> {
        let global = Value::Object(self.vm.realm.global);
        let entry = self
            .vm
            .get_prop(&global, &value::PropertyKey::str(ENTRY_PROMISE_GLOBAL))
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        match self.vm.settle(entry) {
            Ok(settled) => Ok(EntryOutcome::Settled(self.vm.value_to_json(&settled))),
            // A pending entry with a parked effect behind it is a suspension,
            // not a failure; anything else is the ordinary rejection path.
            Err(e) => {
                if !self.vm.suspended_effects.is_empty() {
                    Ok(EntryOutcome::Suspended)
                } else {
                    Err(self.vm.error_to_string_with_stack(&e))
                }
            }
        }
    }

    /// BFS the import graph, compiling each module once and recording how its
    /// requested specifiers resolved (the linker reads `resolved` per record).
    /// Registers each compiled module as an image unit when this VM is imaging,
    /// so the walk order is the unit order on both sides.
    fn compile_entry_graph(
        &mut self,
        entry_key: &str,
        entry_src: &str,
        load: &mut dyn FnMut(&str, &str) -> Result<(String, String), String>,
    ) -> Result<LinkedEntryGraph, String> {
        let mut registry = module::ModuleRegistry::default();
        let mut queue: Vec<(String, String)> = vec![(entry_key.to_string(), entry_src.to_string())];
        let mut entry_cell_of_name = None;
        let mut entry_rec = None;
        let imaging = self.vm.has_image_baseline();
        while let Some((key, src)) = queue.pop() {
            if registry.modules.contains_key(&key) {
                continue;
            }
            let options = self.module_options_for(&key);
            let compiled = compiler::compile_module_with_cached(&src, Some(&key), &options)
                .map_err(|e| format!("compiling module '{key}': {e}"))?;
            let cell_of_name = compiled.cell_of_name.clone();
            let requested = compiled.requested.clone();
            if imaging {
                self.vm
                    .register_image_unit(key.clone(), compiled.proto.clone());
            }
            let mut rec = module::ModuleRecord::new(compiled);
            for spec in &requested {
                let (dep_key, dep_src) = load(spec, &key)?;
                rec.resolved.insert(spec.clone(), dep_key.clone());
                if !registry.modules.contains_key(&dep_key) {
                    queue.push((dep_key, dep_src));
                }
            }
            let rec = std::rc::Rc::new(std::cell::RefCell::new(rec));
            if key == entry_key {
                entry_cell_of_name = Some(cell_of_name);
                entry_rec = Some(rec.clone());
            }
            registry.modules.insert(key, rec);
        }
        let entry_rec = entry_rec.ok_or_else(|| "entry module was not loaded".to_string())?;
        let cell_of_name =
            entry_cell_of_name.ok_or_else(|| "entry module was not compiled".to_string())?;
        Ok((registry, entry_rec, cell_of_name))
    }

    /// The entrypoint value: whatever `run(...)` captured, else the named export.
    fn entry_handler(
        &self,
        entry_rec: &std::rc::Rc<std::cell::RefCell<module::ModuleRecord>>,
        cell_of_name: &std::collections::HashMap<String, u32>,
        slot: &EntrySlot,
        fallback_export: &str,
    ) -> Result<Value, String> {
        slot.borrow()
            .clone()
            .or_else(|| {
                cell_of_name
                    .get(fallback_export)
                    .map(|idx| entry_rec.borrow().cells[*idx as usize].borrow().clone())
            })
            .ok_or_else(|| {
                format!("module did not call run(...) and has no `{fallback_export}` export")
            })
    }

    /// Invoke the entrypoint as `handler(input, chidori)`.
    fn call_entry(&mut self, handler: Value, input: &serde_json::Value) -> Result<Value, String> {
        let arg = self.vm.json_to_value(input);
        let chidori = self
            .chidori
            .as_ref()
            .map_or(Value::Undefined, |c| (**c).clone());
        self.vm
            .call_entry(handler, Value::Undefined, &[arg, chidori])
            .map_err(|e| self.vm.error_to_string_with_stack(&e))
    }

    /// Compile, link, and evaluate the module graph rooted at `entry_src`, then
    /// return the JSON value of the entry module's named export WITHOUT invoking
    /// it. Used for tool-metadata discovery, where the exported `tool` value is a
    /// plain object, not a callable entrypoint.
    pub fn eval_module_export(
        &mut self,
        entry_key: &str,
        entry_src: &str,
        export_name: &str,
        load: &mut dyn FnMut(&str, &str) -> Result<(String, String), String>,
    ) -> Result<serde_json::Value, String> {
        let mut registry = module::ModuleRegistry::default();
        let mut queue: Vec<(String, String)> = vec![(entry_key.to_string(), entry_src.to_string())];
        let mut entry_cell_of_name = None;
        let mut entry_rec = None;
        while let Some((key, src)) = queue.pop() {
            if registry.modules.contains_key(&key) {
                continue;
            }
            let options = self.module_options_for(&key);
            let compiled = compiler::compile_module_with_cached(&src, Some(&key), &options)
                .map_err(|e| format!("compiling module '{key}': {e}"))?;
            let cell_of_name = compiled.cell_of_name.clone();
            let requested = compiled.requested.clone();
            let mut rec = module::ModuleRecord::new(compiled);
            for spec in &requested {
                let (dep_key, dep_src) = load(spec, &key)?;
                rec.resolved.insert(spec.clone(), dep_key.clone());
                if !registry.modules.contains_key(&dep_key) {
                    queue.push((dep_key, dep_src));
                }
            }
            let rec = std::rc::Rc::new(std::cell::RefCell::new(rec));
            if key == entry_key {
                entry_cell_of_name = Some(cell_of_name);
                entry_rec = Some(rec.clone());
            }
            registry.modules.insert(key, rec);
        }

        self.vm
            .run_module_graph(&registry, entry_key)
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;

        let entry_rec = entry_rec.ok_or_else(|| "entry module was not loaded".to_string())?;
        let cell_of_name =
            entry_cell_of_name.ok_or_else(|| "entry module was not compiled".to_string())?;
        let idx = cell_of_name
            .get(export_name)
            .ok_or_else(|| format!("missing exported `{export_name}` value"))?;
        let val = entry_rec.borrow().cells[*idx as usize].borrow().clone();
        let settled = self
            .vm
            .settle(val)
            .map_err(|e| self.vm.error_to_string_with_stack(&e))?;
        Ok(self.vm.value_to_json(&settled))
    }
}

/// Forward a host-effect call through `dispatch`, converting the JSON result to
/// a JS value (or a thrown JS error on failure).
fn forward_effect(
    vm: &mut Vm,
    dispatch: &std::rc::Rc<dyn Fn(&str, &serde_json::Value) -> Result<serde_json::Value, String>>,
    effect: &str,
    args: serde_json::Value,
) -> Result<Value, Value> {
    let suspend = vm.effect_suspend.clone();
    // Past the first parked effect the run is quiescing: every later effect
    // parks unresolved WITHOUT reaching the host, so the durable journal
    // records exactly what the unwinding pause path recorded and no more (an
    // unwind stops the turn dead; a suspension would otherwise let the rest of
    // the turn keep firing effects).
    if suspend.is_some() && !vm.suspended_effects.is_empty() {
        let (_, promise) = vm.register_host_op();
        return Ok(Value::Object(promise));
    }
    match dispatch(effect, &args) {
        Ok(j) => Ok(vm.json_to_value(&j)),
        Err(e) => {
            if suspend.is_some_and(|classify| classify(effect, &e)) {
                // A pause, not a failure: yield a promise nothing will resolve
                // in this leg. The awaiting frame parks, the driver reports
                // `BlockedOnHost`, and the VM is left quiescent — imageable.
                let (id, promise) = vm.register_host_op();
                vm.suspended_effects.push((id, effect.to_string(), e));
                return Ok(Value::Object(promise));
            }
            // A host-effect failure surfaces to JS as a plain `Error` (matching
            // the QuickJS path), so `catch` blocks see `Error: ...`, not
            // `TypeError: ...`.
            Err(vm.make_error(crate::vm::ErrorKind::Error, &e))
        }
    }
}

impl Vm {
    /// Drain microtasks, then settle `v`: if it is a promise, return its
    /// fulfilled value (or its rejection as `Err`); non-promises pass through.
    pub fn settle(&mut self, v: Value) -> Result<Value, Value> {
        let _ = self.run_jobs_until_blocked();
        if let Value::Object(o) = &v {
            let is_promise = matches!(o.borrow().internal, crate::value::Internal::Promise(_));
            if is_promise {
                return match self.promise_state(o) {
                    crate::vm::PromiseState::Fulfilled(val) => Ok(val),
                    crate::vm::PromiseState::Rejected(err) => Err(err),
                    crate::vm::PromiseState::Pending => Err(self.throw_type(
                        "agent promise did not settle (blocked on an unresolved host operation)",
                    )),
                };
            }
        }
        Ok(v)
    }
}

/// Convenience for tests / simple embedding: evaluate and return the completion
/// value's debug rendering.
pub fn eval_to_string(src: &str) -> Result<String, String> {
    let mut engine = Engine::new();
    let v = engine.eval(src)?;
    let s = engine.vm.to_string_lossy(&v);
    Ok(s)
}
