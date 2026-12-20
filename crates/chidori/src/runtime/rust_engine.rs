//! Pure-Rust JS engine integration — the only JavaScript engine.
//!
//! This adapter drives the in-tree `chidori-js` engine for all TypeScript
//! agent, tool, and sub-agent execution (`engine.rs`, `server.rs`, `bindings.rs`).
//!
//! Durability here is the deterministic-replay journal (see
//! `docs/replay.md`), not a VM-image snapshot. Because the
//! journal references the code bundle by content hash, `snapshot`/`restore`
//! round-trip a self-describing blob of `{bundle, effects, journal}` rather than
//! threading the bundle through the trait signature.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use crate::runtime::context::RuntimeContext;
use crate::runtime::snapshot::{
    CryptoPolicy, FsPolicy, HostOperationId, JsRunState, RuntimePolicy, SnapshotCapableJsEngine,
    TimerPolicy, TypeScriptImportPolicy,
};
use crate::runtime::typescript::bindings::HostBindingBackend;
use crate::runtime::typescript::imports::{configure_engine, prepare_module};

pub use chidori_js::replay::ReplayRuntime;

/// Whether to take VM images alongside the replay blob (`CHIDORI_VM_IMAGE`,
/// default on; set `0`/`false` to write journal-only artifacts).
///
/// Images never replace the journal — they ride along in the same artifact and
/// let a restore skip re-execution. Turning them off costs resume latency and
/// nothing else, which is why the escape hatch exists and why it is safe.
fn vm_images_enabled() -> bool {
    !matches!(
        std::env::var("CHIDORI_VM_IMAGE").as_deref(),
        Ok("0") | Ok("false") | Ok("off")
    )
}

/// A durable Rust-engine instance behind the `SnapshotCapableJsEngine` trait.
pub struct RustReplayEngine {
    rt: ReplayRuntime,
    effects: Vec<String>,
}

#[allow(dead_code)] // Embedding surface for the replay engine; only trait-side entry points are wired today.
impl RustReplayEngine {
    /// Begin a fresh durable execution of `bundle`, exposing the named host
    /// effects as global async functions.
    pub fn start(bundle: &str, effects: &[&str]) -> Self {
        let mut rt = ReplayRuntime::record(bundle, effects);
        if vm_images_enabled() {
            rt.enable_imaging();
        }
        RustReplayEngine {
            rt,
            effects: effects.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// The effect name + JSON args for a host op the engine is blocked on.
    pub fn pending_op(&self, id: HostOperationId) -> Option<(String, Value)> {
        self.rt.pending_op(id.0)
    }

    pub fn console(&self) -> &[String] {
        self.rt.console()
    }

    /// Install a JS-level trace observer on the underlying VM so function
    /// enter/exit/suspend/resume become a nested OTEL span tree. Build the
    /// observer with [`crate::runtime::otel::RunSpan::js_trace_observer`] from
    /// the run's span. Off unless installed; gate the call on
    /// [`js_tracing_enabled`].
    pub fn install_trace_sink(&mut self, sink: Box<dyn chidori_js::TraceObserver>) {
        self.rt.vm.trace_sink = Some(sink);
    }
}

/// Whether JS-level tracing should be turned on: opt-in via `CHIDORI_TRACE_JS=1`
/// AND an OTLP endpoint configured (no endpoint ⇒ nowhere to send spans, so stay
/// zero-cost). Default off keeps the engine's hot path untouched.
pub fn js_tracing_enabled() -> bool {
    std::env::var("CHIDORI_TRACE_JS").as_deref() == Ok("1")
        && std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
}

/// Maximum JS-level span nesting depth (bounds span volume on deep recursion).
const JS_TRACE_MAX_DEPTH: usize = 64;

/// Run a TypeScript agent through the pure-Rust `chidori-js` engine end-to-end,
/// returning the agent's output.
///
/// Host effects are routed through `host_core` / `RuntimeContext`, so the
/// durable call log, replay, and the host-call OTEL span tree (including nesting
/// under `tool` calls) all behave consistently. When [`js_tracing_enabled`], a
/// JS-level trace observer is installed so function enter/exit becomes spans
/// nested under the run's host-call tree.
///
/// Agents export an async/sync `agent(input)` (or call `run(handler)`) and use
/// the global `chidori` object. The full `chidori.*` effect surface (`log`,
/// `input`, `prompt`, `tool`, `callAgent`, `http`, `memory`, `template`,
/// `checkpoint`, `workspace.*`) is wired through the shared
/// [`HostBindingBackend`], with policy enforcement and MCP. Relative and `node:`
/// multi-file imports are resolved and linked by the engine; nested TypeScript
/// tools and sub-agents run natively on this same engine.
pub(crate) fn run_agent(
    path: &Path,
    source: &str,
    inputs: &Value,
    backend: &HostBindingBackend,
) -> Result<Value> {
    // When OS isolation is enabled, run the agent in a sandboxed child process
    // and broker its host effects back here over a pipe (see
    // `crate::runtime::isolate` and `docs/os-isolation-plan.md`). Only the
    // runtime backend is isolated — the recorder/metadata backend has no live
    // host machinery to broker into.
    if crate::runtime::isolate::enabled() && backend.runtime_ctx().is_some() {
        return crate::runtime::isolate::run_agent_isolated(path, source, inputs, backend);
    }
    // Agents define their entrypoint with `run(handler)`; fall back to a legacy
    // `agent` export if `run(...)` wasn't called.
    run_module(
        path,
        source,
        "agent",
        inputs,
        Rc::new(InProcessHost::new(backend.clone())),
    )
}

const ERROR_NAMES: &[&str] = &[
    "Error",
    "TypeError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
    "EvalError",
    "URIError",
    "AggregateError",
];

/// Reframe a chidori-js entrypoint error so an uncaught JS exception surfaces
/// as `JavaScript exception: <message>` — the shape the durable format, the
/// host-call span tree, and the SDKs expect. chidori-js stringifies a thrown
/// `Error` as `"<Name>: <message>"`; for the classic single-line shape we
/// strip the standard error-class prefix to recover the bare message and
/// apply the host framing. An error carrying stack frames (recorded on
/// `.stack` during unwinding) keeps its class name: the multi-line shape is
/// new, nothing parses its head line as a bare message, and `TypeError` vs
/// `RangeError` is diagnostic signal the CLI report should show.
///
/// Frames are positions in the original TypeScript: the engine executes the
/// `.ts` source directly, so there is no transpiled coordinate space and
/// nothing to remap at any display boundary.
///
/// Idempotent: a nested error re-enters the awaiting engine as
/// `Error: JavaScript exception: <inner>`, so an input already carrying this
/// framing is collapsed rather than double-prefixed. Pause sentinels pass
/// through untouched — control flow, not exceptions, detected by substring in
/// `engine.rs` / `host_core`.
fn js_exception_message(err: &str) -> String {
    if crate::runtime::errors::RunInterrupt::from_message(err).is_some() {
        return err.to_string();
    }
    let (head, rest) = err.split_once('\n').unwrap_or((err, ""));
    let bare = ERROR_NAMES
        .iter()
        .find_map(|n| head.strip_prefix(&format!("{n}: ")))
        .unwrap_or(head);
    // Already framed by a nested tool/sub-agent engine: collapse the layers so
    // exactly one `JavaScript exception:` prefix survives, frames intact.
    if let Some(inner) = bare.strip_prefix("JavaScript exception: ") {
        return join_message(&format!("JavaScript exception: {inner}"), rest);
    }
    if rest.is_empty() {
        // Single line: strip the error class for the classic bare-message shape.
        return format!("JavaScript exception: {bare}");
    }
    // Frame-carrying: keep the class name (diagnostic signal for the report).
    format!("JavaScript exception: {err}")
}

/// Reattach a frame block (`rest`, everything after the first newline) to a
/// rebuilt head line.
fn join_message(head: &str, rest: &str) -> String {
    if rest.is_empty() {
        head.to_string()
    } else {
        format!("{head}\n{rest}")
    }
}

thread_local! {
    /// The directory tree stack-frame source reads are confined to (see
    /// [`read_project_source`]). Set to the entry agent's workspace root as a
    /// JS-running CLI command starts — on EVERY thread that renders errors:
    /// the command thread (`--stream` failure events) and the process main
    /// thread (`main::report_cli_error`), see `main::display_project_root_of`.
    /// Deliberately thread-local rather than a process global so parallel
    /// tests can each confine to their own temp root; unset (falls back to
    /// the current directory) in the library and tests that don't establish
    /// one.
    static DISPLAY_PROJECT_ROOT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Confine stack-frame source reads to `root` (the entry agent's workspace
/// root). Called once as a JS-running command starts, so error rendering can
/// read the agent's own files — wherever on disk they live — while still
/// refusing paths outside the project. See [`read_project_source`].
#[allow(dead_code)] // Called from the `chidori` binary; dead in the lib-only build.
pub(crate) fn set_display_project_root(root: PathBuf) {
    DISPLAY_PROJECT_ROOT.with(|r| *r.borrow_mut() = Some(root));
}

/// Read a stack-frame's source file, but ONLY when it resolves inside the
/// project (the entry agent's workspace root, or the current directory when no
/// root was set). A frame's file comes from the thrown error's `.stack`, which
/// agent code can overwrite with any string — an unconfined read would let a
/// hostile agent dump an arbitrary file (`/etc/passwd`, an env-file) into the
/// operator's terminal as a bogus "source snippet". Genuine engine frames name
/// modules the run loaded, all under the workspace root, so they still
/// resolve; `node:` shims and spoofed paths that escape the root do not.
/// Returns `None` when the path is unreadable, escapes the root, or the root
/// can't be determined.
#[allow(dead_code)] // Used by the binary (main::report_cli_error) and tests.
pub(crate) fn read_project_source(file: &str) -> Option<String> {
    let root = DISPLAY_PROJECT_ROOT
        .with(|r| r.borrow().clone())
        .or_else(|| std::env::current_dir().ok())?;
    read_project_source_within(&root, file)
}

/// As [`read_project_source`], but confined to an explicit `root` instead of
/// the thread-local display root — for surfaces whose display boundary is not
/// the CLI process's JS thread (the HTTP server's session errors). An empty
/// root (the parent of a bare `agent.ts`) means the current directory.
pub(crate) fn read_project_source_within(root: &Path, file: &str) -> Option<String> {
    let root = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    };
    let root = root.canonicalize().ok()?;
    let full = Path::new(file).canonicalize().ok()?;
    full.starts_with(&root)
        .then(|| std::fs::read_to_string(&full).ok())
        .flatten()
}

// Used by the `chidori` binary (main::report_cli_error) and tests; the lib
// target compiles the module tree without main.rs, so it sees these as dead.
#[allow(dead_code)]
/// One parsed `    at name (file:line:col)` stack-frame line. `file` is the
/// engine's module key — the real path for agent files, `node:x` for builtin
/// shims — and is `None` for unlabeled frames (`at f (3:1)` / bare `at f`).
pub(crate) struct StackFrame<'a> {
    pub(crate) name: &'a str,
    pub(crate) file: Option<&'a str>,
    pub(crate) line: u32,
    pub(crate) col: u32,
}

// Used by the `chidori` binary (main::report_cli_error) and tests; the lib
// target compiles the module tree without main.rs, so it sees these as dead.
#[allow(dead_code)]
/// Parse one frame line as rendered by `chidori_js`'s unwind recorder.
pub(crate) fn parse_stack_frame(line: &str) -> Option<StackFrame<'_>> {
    let rest = line.strip_prefix("    at ")?;
    let open = rest.rfind(" (")?;
    let name = &rest[..open];
    let pos = rest[open + 2..].strip_suffix(')')?;
    // Split from the right: `col`, `line`, then everything left (which may
    // itself contain `:`, e.g. `node:fs` or a Windows drive) is the file.
    let (rest_pos, col) = pos.rsplit_once(':')?;
    let col: u32 = col.parse().ok()?;
    match rest_pos.rsplit_once(':') {
        Some((file, line)) => match line.parse::<u32>() {
            Ok(line) => Some(StackFrame {
                name,
                file: Some(file),
                line,
                col,
            }),
            // `node:fs:3` style keys parse above; a non-numeric middle means
            // the whole `rest_pos` was a lineless label — not a frame we know.
            Err(_) => None,
        },
        None => rest_pos.parse::<u32>().ok().map(|line| StackFrame {
            name,
            file: None,
            line,
            col,
        }),
    }
}

/// Run a nested TypeScript **tool** file natively on the rust engine (G4).
///
/// Run a nested TypeScript **sub-agent** file natively on the rust engine (G4).
/// Invokes the `agent(input)` entrypoint, threading the same `backend` (hence
/// the same `RuntimeContext`) so the sub-agent's host effects nest under the
/// parent call and share the durable call log, policy, MCP, and OTEL span tree.
pub(crate) fn run_agent_file(
    path: &Path,
    input: &Value,
    backend: &HostBindingBackend,
) -> Result<Value> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("reading sub-agent {}: {e}", path.display()))?;
    run_module(
        path,
        &source,
        "agent",
        input,
        Rc::new(InProcessHost::new(backend.clone())),
    )
}

/// The host surface [`run_module`] needs, routed by op name. This is the single
/// seam that the OS-isolation worker replaces with a pipe (see
/// [`crate::runtime::isolate`] and `docs/os-isolation-plan.md`): in-process it is
/// [`InProcessHost`] (which forwards straight to the durable host machinery);
/// in the worker it is a `BrokeredHost` that serializes each call over to the
/// parent. Because every `chidori.*` effect and captured native already flows
/// through one synchronous `(name, args) -> JSON` call, brokering is a drop-in.
pub(crate) trait RunHost {
    /// Route a single host op to its handler and return the JSON result. `op` is
    /// a `chidori.*` effect name (`log`, `prompt`, `http`, …), a `__chidori_*`
    /// captured native, `"__chidori_dom_render"` (args = the drained DOM batch),
    /// or `"__module_load"` (`{specifier, importer}` → `{key, source}`).
    fn call(&self, op: &str, args: &Value) -> std::result::Result<Value, String>;

    /// The determinism prelude to `eval` before user code, or `None` to install
    /// neither the prelude nor the captured-effect sync natives (the recorder
    /// backend, which has no runtime policy/context).
    fn prelude(&self) -> Option<String>;

    /// An optional JS-level trace observer to install on the VM for this run.
    fn trace_sink(&self, _js: &str) -> Option<Box<dyn chidori_js::TraceObserver>> {
        None
    }

    /// The durable context mainline pause imaging writes into and reads back
    /// from (§5.2). `None` — the default — keeps the classic unwinding pause:
    /// the recorder backend has no context at all, and the isolate worker's VM
    /// lives in another process, where an image has no artifact to ride in.
    fn image_ctx(&self) -> Option<RuntimeContext> {
        None
    }
}

/// Route a host op against an in-process [`HostBindingBackend`]. Shared by
/// [`InProcessHost`] and the isolate broker loop
/// ([`crate::runtime::isolate::supervisor`]) so both reach the identical
/// handlers — the only difference is whether the call arrived inline or over a
/// pipe. `sync` is the captured-effect native dispatch
/// ([`build_sync_native_dispatch`]), present only for the runtime backend.
pub(crate) fn route_host_op(
    backend: &HostBindingBackend,
    sync: Option<&Rc<dyn Fn(&str, &Value) -> std::result::Result<Value, String>>>,
    op: &str,
    args: &Value,
) -> std::result::Result<Value, String> {
    if op == "__module_load" {
        let specifier = args
            .get("specifier")
            .and_then(|v| v.as_str())
            .ok_or("__module_load: missing `specifier`")?;
        let importer = args
            .get("importer")
            .and_then(|v| v.as_str())
            .ok_or("__module_load: missing `importer`")?;
        let (key, source) = load_module_source(specifier, importer)?;
        return Ok(serde_json::json!({ "key": key, "source": source }));
    }
    if op == "__chidori_run_metrics" {
        // End-of-run metering report from the engine (in-process or brokered
        // from the isolate worker). Not a durable call — it lands on the
        // context and is persisted as `metrics.json` at the next safepoint;
        // a backend without a context (the recorder) drops it.
        if let Some(ctx) = backend.runtime_ctx() {
            ctx.set_run_metrics(args.clone());
        }
        return Ok(Value::Null);
    }
    if op == "__chidori_dom_render" {
        let ctx = backend
            .runtime_ctx()
            .ok_or("dom_render: no runtime context")?;
        return crate::runtime::host_core::execute_durable_json_call(
            ctx,
            "dom_render",
            Value::Null,
            || Ok(args.clone()),
        )
        .map_err(|e| e.to_string());
    }
    // The captured natives are matched by exact name (not the `__chidori_` prefix)
    // so sibling host ops that share the prefix — e.g. the `__chidori_http` op the
    // fetch polyfill calls — still fall through to the async effect dispatch.
    if SYNC_NATIVE_NAMES.iter().any(|(n, _)| *n == op) {
        let sync = sync.ok_or("captured natives unavailable on this backend")?;
        return sync(op, args);
    }
    backend.dispatch(op, args)
}

/// The in-process [`RunHost`]: forwards every op straight into the durable host
/// machinery on the same thread (the historical behaviour, now behind the trait).
pub(crate) struct InProcessHost {
    backend: HostBindingBackend,
    sync: Option<Rc<dyn Fn(&str, &Value) -> std::result::Result<Value, String>>>,
}

impl InProcessHost {
    pub(crate) fn new(backend: HostBindingBackend) -> Self {
        let sync = match (backend.runtime_policy(), backend.runtime_ctx()) {
            (Some(policy), Some(ctx)) => Some(build_sync_native_dispatch(ctx.clone(), policy)),
            _ => None,
        };
        InProcessHost { backend, sync }
    }
}

impl RunHost for InProcessHost {
    fn call(&self, op: &str, args: &Value) -> std::result::Result<Value, String> {
        route_host_op(&self.backend, self.sync.as_ref(), op, args)
    }

    fn prelude(&self) -> Option<String> {
        self.backend
            .runtime_policy()
            .map(|policy| rust_engine_prelude(&policy))
    }

    fn trace_sink(&self, js: &str) -> Option<Box<dyn chidori_js::TraceObserver>> {
        if !js_tracing_enabled() {
            return None;
        }
        let run = self.backend.runtime_ctx()?.otel_run()?;
        Some(Box::new(run.js_trace_observer(js, JS_TRACE_MAX_DEPTH)))
    }

    fn image_ctx(&self) -> Option<RuntimeContext> {
        self.backend.runtime_ctx().cloned()
    }
}

/// Resource limits applied to every rust-engine agent run, read from the
/// environment so a deployment can tune (or disable) each without a rebuild.
struct ExecutionLimits {
    /// Opcode budget — bounds *pure-JS compute* and is latency-independent (time
    /// blocked in a synchronous host effect does not consume it), so a runaway
    /// `while (true) {}` terminates with a `RangeError`. `None` disables.
    /// Env `CHIDORI_JS_OP_BUDGET` (default 5e9; `0` disables).
    op_budget: Option<u64>,
    /// Live heap growth ceiling in bytes for this run, enforced by the watchdog
    /// via the counting allocator's per-run meter (allocations made on the run's
    /// own thread — see [`crate::mem_guard`]). `None` disables. Env
    /// `CHIDORI_JS_MEM_CAP_MB` (default 4096; `0` disables).
    mem_cap: Option<usize>,
    /// Watchdog sampling interval for the memory cap and deadline checks.
    /// Env `CHIDORI_JS_MEM_POLL_MS` (default 10; clamped to at least 1).
    /// A run can overshoot the cap by what it allocates within one interval,
    /// so tighten this together with the cap when confining untrusted code.
    poll_interval: Duration,
    /// Optional wall-clock deadline. `None` disables (the default).
    /// Env `CHIDORI_JS_DEADLINE_MS`.
    ///
    /// CAUTION: wall-clock time includes time blocked in *synchronous host
    /// effects* (LLM / tool / http calls run inline on this thread), so a tight
    /// deadline can abort an agent that is merely waiting on a slow tool. It is
    /// off by default for that reason — prefer `op_budget` to bound compute.
    /// Enable it only where host effects are known-fast (e.g. confining untrusted
    /// code with a short hard limit).
    deadline: Option<Duration>,
}

thread_local! {
    /// The opcode budget forced by an [`OpBudgetOverride`] on this thread:
    /// `None` = no override (the env decides), `Some(None)` = disabled,
    /// `Some(Some(n))` = exactly `n`.
    static OP_BUDGET_OVERRIDE: std::cell::Cell<Option<Option<u64>>> =
        const { std::cell::Cell::new(None) };
}

/// Scoped, thread-local override of the opcode budget for in-process runs
/// started on the current thread (`run_module` installs the limits on the
/// thread it is called from), restored on drop. It exists so an embedder or a
/// test can bound one run's compute without mutating `CHIDORI_JS_OP_BUDGET`:
/// that env var is process-global, so setting it races every concurrent run
/// in the process (a parallel test, a server request) — they would observe a
/// budget they did not ask for. An OS-isolated run executes in a worker
/// process and still reads the budget from the worker's environment.
///
/// `!Send`: the guard must be dropped on the thread whose override it holds.
#[allow(dead_code)] // Used by the lib's node-compat runner and tests; dead in the binary build.
pub(crate) struct OpBudgetOverride {
    previous: Option<Option<u64>>,
    _not_send: std::marker::PhantomData<*const ()>,
}

#[allow(dead_code)] // See the struct.
impl OpBudgetOverride {
    /// Force the opcode budget to `budget` (`None` disables it) for runs on
    /// this thread until the returned guard drops. Nests: dropping restores
    /// whatever override (or none) was in force before.
    pub(crate) fn set(budget: Option<u64>) -> Self {
        let previous = OP_BUDGET_OVERRIDE.with(|cell| cell.replace(Some(budget)));
        OpBudgetOverride {
            previous,
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for OpBudgetOverride {
    fn drop(&mut self) {
        OP_BUDGET_OVERRIDE.with(|cell| cell.set(self.previous));
    }
}

impl ExecutionLimits {
    fn from_env() -> Self {
        let mut limits = Self::from_lookup(|key| std::env::var(key).ok());
        if let Some(forced) = OP_BUDGET_OVERRIDE.with(std::cell::Cell::get) {
            limits.op_budget = forced;
        }
        limits
    }

    /// Parse the limits from `lookup` (the environment, in production) — a
    /// pure function of its input so the parsing is testable without touching
    /// process-global state.
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let env_u64 = |key: &str| lookup(key).and_then(|v| v.trim().parse::<u64>().ok());
        let op_budget = match env_u64("CHIDORI_JS_OP_BUDGET").unwrap_or(5_000_000_000) {
            0 => None,
            n => Some(n),
        };
        let mem_cap = match env_u64("CHIDORI_JS_MEM_CAP_MB").unwrap_or(4096) {
            0 => None,
            mb => Some((mb as usize).saturating_mul(1024 * 1024)),
        };
        let deadline = match env_u64("CHIDORI_JS_DEADLINE_MS").unwrap_or(0) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        };
        let poll_interval =
            Duration::from_millis(env_u64("CHIDORI_JS_MEM_POLL_MS").unwrap_or(10).max(1));
        ExecutionLimits {
            op_budget,
            mem_cap,
            poll_interval,
            deadline,
        }
    }
}

/// RAII guard that installs the execution limits on a VM and, when a memory cap
/// or deadline is configured, runs a background watchdog that trips the VM's
/// cooperative-cancellation flag once either is exceeded. The watchdog is always
/// joined on drop — including the panic-unwind path — so it never outlives the
/// run or leaks a thread.
struct ExecutionGuard {
    done: Arc<AtomicBool>,
    watchdog: Option<JoinHandle<()>>,
    /// Keeps the per-run allocation meter registered on the run thread for the
    /// lifetime of the run. Declared after `watchdog` is irrelevant — `Drop`
    /// joins the watchdog explicitly before this guard unregisters.
    _meter: Option<crate::mem_guard::RunMeterGuard>,
    /// The opcode budget installed at run start; with the VM's remaining
    /// budget at run end this yields the exact opcode count consumed.
    initial_op_budget: Option<u64>,
    /// The heap cap in force, echoed into the run's metrics.
    mem_cap: Option<usize>,
    /// The run thread's CPU clock at install, so metrics can report the
    /// run's actual CPU time (excludes time blocked in host effects).
    start_cpu_ns: Option<u64>,
}

/// The calling thread's CPU time (CLOCK_THREAD_CPUTIME_ID), for run metering.
#[cfg(unix)]
fn thread_cpu_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` writes a single well-formed timespec we own.
    (unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0)
        .then(|| ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64)
}

#[cfg(not(unix))]
fn thread_cpu_ns() -> Option<u64> {
    None
}

impl ExecutionGuard {
    fn install(vm: &mut chidori_js::Vm) -> Self {
        let limits = ExecutionLimits::from_env();
        if let Some(budget) = limits.op_budget {
            vm.op_budget = Some(budget);
        }
        let interrupt = Arc::new(AtomicBool::new(false));
        vm.interrupt = Some(interrupt.clone());

        // Per-run accounting: register a meter on this thread (the thread the
        // VM runs on) so the cap measures this run's own allocations rather
        // than process-wide growth — concurrent runs no longer trip each
        // other's caps. Installed unconditionally: even with no cap to
        // enforce, the meter's high-water mark is the run's peak-heap metric.
        let meter_guard = Some(crate::mem_guard::RunMeterGuard::install());

        let done = Arc::new(AtomicBool::new(false));
        // Only spend a thread when there is something time- or memory-based to
        // watch; the opcode budget is enforced inline by the VM and needs none.
        let watchdog = if limits.mem_cap.is_some() || limits.deadline.is_some() {
            let done_w = done.clone();
            let deadline_at = limits.deadline.map(|d| Instant::now() + d);
            let mem_cap = limits.mem_cap;
            let meter = meter_guard.as_ref().map(|g| g.handle());
            let poll_interval = limits.poll_interval;
            Some(std::thread::spawn(move || loop {
                if done_w.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(at) = deadline_at {
                    if Instant::now() >= at {
                        interrupt.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                if let (Some(cap), Some(meter)) = (mem_cap, meter.as_ref()) {
                    if crate::mem_guard::run_meter_bytes(meter) > cap {
                        interrupt.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                std::thread::sleep(poll_interval);
            }))
        } else {
            None
        };
        ExecutionGuard {
            done,
            watchdog,
            _meter: meter_guard,
            initial_op_budget: limits.op_budget,
            mem_cap: limits.mem_cap,
            start_cpu_ns: thread_cpu_ns(),
        }
    }

    /// The run's engine metering, read back at run end: the exact opcode
    /// count the VM's budget accounting maintained and the peak heap the
    /// per-run meter saw, plus the caps they ran under. This is the number
    /// the VM always counted but never reported — a fleet can enforce AND
    /// bill on it.
    fn metrics(&self, vm: &chidori_js::Vm) -> Value {
        let ops_used = self
            .initial_op_budget
            .and_then(|initial| vm.op_budget.map(|left| initial.saturating_sub(left)));
        let peak = self
            ._meter
            .as_ref()
            .map(|m| crate::mem_guard::run_meter_peak_bytes(&m.handle()));
        // Same thread that ran the VM, so the delta is this run's compute —
        // time blocked in host effects is not CPU time and is excluded.
        let cpu_ms = self
            .start_cpu_ns
            .zip(thread_cpu_ns())
            .map(|(start, now)| now.saturating_sub(start) / 1_000_000);
        serde_json::json!({
            "ops_used": ops_used,
            "op_budget": self.initial_op_budget,
            "peak_heap_bytes": peak,
            "mem_cap_bytes": self.mem_cap,
            "cpu_ms": cpu_ms,
        })
    }
}

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(handle) = self.watchdog.take() {
            let _ = handle.join();
        }
    }
}

/// Recover a human-readable message from a caught panic payload.
fn panic_payload_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Run `source` (TypeScript, executed directly) as a module on a fresh `chidori-js` engine, and
/// invoke its entrypoint with `input`. The entrypoint is whatever the module
/// passed to `run(handler)`, or `fallback_export` (e.g. `agent` for agents). The
/// VM's `chidori.*` effects are forwarded to `backend.dispatch`, the durable
/// host machinery in `host_core`.
pub(crate) fn run_module(
    path: &Path,
    source: &str,
    fallback_export: &str,
    input: &Value,
    host: Rc<dyn RunHost>,
) -> Result<Value> {
    run_module_inner(path, source, fallback_export, input, host, true)
}

/// How far [`run_module_inner`]'s driven engine got.
enum ModuleOutcome {
    /// The entry settled — the classic result (`Err` is a JS exception string,
    /// pause sentinels included).
    Done(std::result::Result<Value, String>),
    /// The run parked at a quiescent point under mainline pause imaging
    /// (§5.2). The payload is the pause text the classic unwind would have
    /// raised, so every caller upstream sees the identical error.
    Paused(String),
    /// A stored VM image did not apply to the engine built for it. The caller
    /// discards this engine and re-runs with re-execution; the journal is
    /// untouched, so nothing has been consumed.
    ImageRejected(String),
}

thread_local! {
    /// Only the outermost module of a run images. Sub-agents, tool files and
    /// nested `run_module` calls drive their own engines against the SAME
    /// durable context — letting a nested engine write the run's image would
    /// describe a program that is not the one the run resumes.
    static IMAGING_ENGAGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Claims mainline imaging for the outermost `run_module` on this thread.
struct ImagingClaim;

impl ImagingClaim {
    fn take() -> Option<ImagingClaim> {
        IMAGING_ENGAGED.with(|engaged| {
            if engaged.get() {
                None
            } else {
                engaged.set(true);
                Some(ImagingClaim)
            }
        })
    }
}

impl Drop for ImagingClaim {
    fn drop(&mut self) {
        IMAGING_ENGAGED.with(|engaged| engaged.set(false));
    }
}

fn run_module_inner(
    path: &Path,
    source: &str,
    fallback_export: &str,
    input: &Value,
    host: Rc<dyn RunHost>,
    allow_image_restore: bool,
) -> Result<Value> {
    // Admission: the entry must parse and its imports must be allowed. `Node`
    // accepts relative `./foo` imports *and* allowlisted `node:` builtins (the
    // `chidori:agent` SDK import is ambient — see `configure_engine`). This is
    // the durable default so `node:fs`/`crypto`/`timers` reach the
    // captured-effect natives installed below.
    //
    // There is no transpile step: the engine executes the TypeScript `source`
    // directly, so `js` below IS the author's source text.
    prepare_module(path, source, TypeScriptImportPolicy::Node)?;
    let js = source;

    // Mainline pause imaging (§5.2), on unless `CHIDORI_MAINLINE_IMAGE=0`. `_claim` keeps it to the outermost module of the run; the
    // context is what the image is written into and read back from, so a host
    // without one (the recorder backend, the isolate worker) keeps the classic
    // unwinding pause.
    let (image_ctx, _claim) = match crate::runtime::mainline_image::enabled()
        .then(ImagingClaim::take)
        .flatten()
    {
        Some(claim) => (host.image_ctx(), Some(claim)),
        None => (None, None),
    };

    let mut engine = chidori_js::Engine::new();
    configure_engine(&mut engine);
    if let Some(sink) = host.trace_sink(js) {
        engine.vm.trace_sink = Some(sink);
    }
    // Captured-effect natives (`node:` crypto/fs) + the determinism prelude
    // (process env, TextEncoder/atob, Web Crypto, virtual timers). Installed only
    // when the host exposes a runtime policy — the recorder/metadata backend has
    // none, and its `node:`-using agent code doesn't run there. The sync natives
    // are routed back through `host.call`, so the in-process host reaches
    // `build_sync_native_dispatch` while the isolate worker brokers them to the
    // parent process (where the VFS / captured-crypto state lives).
    if let Some(prelude) = host.prelude() {
        let h = host.clone();
        let sync: Rc<dyn Fn(&str, &Value) -> std::result::Result<Value, String>> =
            Rc::new(move |name, args| h.call(name, args));
        engine.install_sync_natives(SYNC_NATIVE_NAMES, sync);
        // `eval_cached`: these setup scripts are evaluated verbatim on every
        // fresh engine (each run, resume re-execution, tool file, sub-agent),
        // so their compile step is memoized per thread; execution — which must
        // run to populate this engine's realm — is unchanged.
        engine
            .eval_cached(&prelude)
            .map_err(|e| anyhow::anyhow!("installing node: builtin prelude: {e}"))?;
    }
    let dispatch: Rc<dyn Fn(&str, &Value) -> std::result::Result<Value, String>> = {
        let h = host.clone();
        Rc::new(move |effect: &str, args: &Value| h.call(effect, args))
    };
    engine.install_chidori_effects(dispatch);
    // Install the JS-level `chidori` SDK sugar (chidori.util.{tryCall,retry,
    // parallel}, the chidori.memory namespace, and the chidori.actors handle
    // wrappers). These are pure-JS helpers layered on top of the native host
    // object, so they must run *after* `install_chidori_effects` (the memory
    // and actors sugar wrap their native bindings, and the script's guarded
    // workspace shim no-ops because the rust engine already exposes a native
    // `chidori.workspace`). Without this, `chidori.util.retry(...)` /
    // `chidori.memory.set(...)` calls hit `undefined is not a function`.
    engine
        .eval_cached(crate::runtime::typescript::helpers::CHIDORI_JS_HELPERS_SCRIPT)
        .map_err(|e| anyhow::anyhow!("installing chidori JS SDK helpers: {e}"))?;
    // Install the base networking surface (`globalThis.fetch` + Headers/Request/
    // Response) over the captured `__chidori_http` host op that
    // `install_chidori_effects` just defined. This replaces the platform's
    // networking APIs, so every network call — including ones made inside a
    // dependency — is policy-gated, pausable, and recorded. The `node:http`/
    // `node:https` client shims route through the same host op.
    engine
        .eval_cached(crate::runtime::typescript::helpers::FETCH_POLYFILL)
        .map_err(|e| anyhow::anyhow!("installing fetch polyfill: {e}"))?;

    // Virtual DOM (additive): agents get a `document` / `window`, and a durable
    // `chidori.renderDOM()` that flushes the pending mutation batch through the
    // host boundary as a journaled `dom_render` effect — recorded live, served
    // from the journal on replay (so resume/branch reproduce the rendered output
    // without re-flushing). Building the DOM tree is a pure re-derivation of the
    // re-run, so node ids stay deterministic across replay.
    let dom_handle = engine.install_dom();
    {
        let h = host.clone();
        let dom = dom_handle.clone();
        // Drain the pending DOM mutation batch in the engine's process, then hand
        // it to the host to journal: the in-process host runs it through
        // `execute_durable_json_call`; the isolate worker ships the batch over the
        // pipe and the parent journals it. Either way the rendered output is
        // recorded live and served from the journal on replay.
        let dom_dispatch: Rc<dyn Fn(&str, &Value) -> std::result::Result<Value, String>> =
            Rc::new(move |name: &str, _args: &Value| match name {
                "__chidori_dom_render" => {
                    let batch =
                        serde_json::to_value(dom.drain_render_batch()).unwrap_or(Value::Null);
                    h.call("__chidori_dom_render", &batch)
                }
                _ => Ok(Value::Null),
            });
        engine.install_sync_natives(&[("__chidori_dom_render", 0)], dom_dispatch);
    }
    engine
        .eval(
            "globalThis.chidori.renderDOM = function () { return globalThis.__chidori_dom_render(); };",
        )
        .map_err(|e| anyhow::anyhow!("installing chidori.renderDOM: {e}"))?;

    let slot = engine.install_entrypoint();
    // Wrap the native `run` registrar with input-schema validation
    // (`run(handler, { inputSchema })`): a Standard Schema validator or a
    // plain JSON Schema checked before the first line of agent code runs.
    // Must evaluate after `install_entrypoint` (it closes over the native
    // registrar) and before the module graph evaluates.
    engine
        .eval_cached(crate::runtime::typescript::helpers::INPUT_SCHEMA_SCRIPT)
        .map_err(|e| anyhow::anyhow!("installing input-schema validation: {e}"))?;

    // §5.2: from here on the engine is at the state both sides of an image can
    // reproduce for free — fresh realm plus the preludes, effect natives, SDK
    // sugar, fetch polyfill, DOM and entrypoint registrar installed above, in
    // that order. Everything after this is the program, which is what the
    // image carries. The baseline digest is what catches a violation of "same
    // construction, same scripts, same order", and a mismatch declines the
    // image rather than resuming wrong.
    if image_ctx.is_some() {
        // Pause-capable effects suspend instead of throwing, so a pause leaves
        // a parked host promise and a quiescent VM.
        engine.vm.effect_suspend = Some(Rc::new(
            crate::runtime::mainline_image::is_suspendable_pause,
        ));
        engine.vm.mark_image_baseline();
    }

    let entry_key = path.to_string_lossy().to_string();
    // Resolve each `(specifier, importer)` to a sibling `.ts`/`.js` file (or, for
    // `node:` specifiers, the synthetic builtin shim) and hand the linker its
    // source, untouched (the engine compiles TypeScript directly). `node:` shims and vendored packages are pure
    // string lookups resolved here (identically in-process and in the worker);
    // only the disk-reading sibling resolution is routed through `host.call` so
    // the isolate worker — which has no filesystem — brokers it to the parent.
    let mut load = host_module_loader(host.clone());

    // Install per-run resource limits (opcode budget + memory/deadline watchdog)
    // before any agent code runs, and isolate the host from an engine panic: a
    // bug in the interpreter must surface as an error, not unwind into the server.
    let guard = ExecutionGuard::install(&mut engine.vm);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &image_ctx {
        None => ModuleOutcome::Done(engine.run_entrypoint_graph(
            &entry_key,
            js,
            input,
            &slot,
            fallback_export,
            &mut load,
        )),
        Some(ctx) => drive_imaged(
            &mut engine,
            ctx,
            &entry_key,
            js,
            input,
            &slot,
            fallback_export,
            &mut load,
            allow_image_restore,
        ),
    }));
    // The image has to be taken while the engine is still alive, and only at
    // the quiescent point a suspension leaves behind.
    if let (Ok(ModuleOutcome::Paused(_)), Some(ctx)) = (&outcome, &image_ctx) {
        crate::runtime::mainline_image::capture(ctx, &engine, &entry_key, js);
    }
    // Metering read-back: report the exact opcode count and peak heap to the
    // host (which persists it as the run's `metrics.json`) before the VM is
    // disposed. Best-effort — a host without a journal (the recorder
    // backend) answers null and nothing is stored. Read before `dispose` so
    // the budget accounting is still intact.
    let _ = host.call("__chidori_run_metrics", &guard.metrics(&engine.vm));
    // Return the VM's heap: the result is already a host `serde_json::Value`,
    // so nothing from this run needs to outlive it.
    engine.vm.dispose();
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(panic) => {
            return Err(anyhow::anyhow!(
                "rust engine panicked: {}",
                panic_payload_message(panic.as_ref())
            ))
        }
    };
    match outcome {
        // A pause sentinel that unwound through the VM is a stringified JS
        // exception here — re-type it immediately so everything upstream can
        // downcast to `RunInterrupt` instead of re-parsing the message.
        ModuleOutcome::Done(result) => {
            if result.is_ok() {
                // The run settled: whatever image this run left behind now
                // describes a program that no longer exists.
                if let Some(ctx) = &image_ctx {
                    let _ = crate::runtime::mainline_image::clear(ctx);
                }
            }
            result.map_err(
                |e| match crate::runtime::errors::RunInterrupt::from_message(&e) {
                    Some(interrupt) => anyhow::Error::new(interrupt),
                    None => anyhow::anyhow!(js_exception_message(&e)),
                },
            )
        }
        // A suspension surfaces as the identical error the unwind raised, so
        // the pause bookkeeping upstream (`engine.rs::surface_pause`) is
        // reached by exactly the same route.
        ModuleOutcome::Paused(text) => Err(
            match crate::runtime::errors::RunInterrupt::from_message(&text) {
                Some(interrupt) => anyhow::Error::new(interrupt),
                None => anyhow::anyhow!(js_exception_message(&text)),
            },
        ),
        // Nothing was consumed from the journal, so the fallback is a plain
        // re-run of this same module with re-execution.
        ModuleOutcome::ImageRejected(why) => {
            tracing::debug!(reason = %why, "mainline VM image did not restore; re-executing");
            // The retry installs its own opcode budget / watchdog and claims
            // imaging for itself, so this attempt's must be released first.
            drop(guard);
            drop(_claim);
            run_module_inner(path, source, fallback_export, input, host, false)
        }
    }
}

/// Drive the engine with mainline pause imaging engaged (§5.2): restore a
/// stored image when one applies to this resume, otherwise execute — either way
/// reporting a suspension rather than an unwind.
#[allow(clippy::too_many_arguments)]
fn drive_imaged(
    engine: &mut chidori_js::Engine,
    ctx: &RuntimeContext,
    entry_key: &str,
    js: &str,
    input: &Value,
    slot: &chidori_js::EntrySlot,
    fallback_export: &str,
    load: &mut dyn FnMut(&str, &str) -> std::result::Result<(String, String), String>,
    allow_image_restore: bool,
) -> ModuleOutcome {
    let restored = if allow_image_restore {
        crate::runtime::mainline_image::accept(ctx, entry_key, js)
    } else {
        None
    };
    let outcome = match restored {
        Some(accepted) => {
            // Reproduce the compilation units the imaging side registered —
            // same graph, same walk — then rebuild the post-baseline heap. A
            // rejection here leaves the journal untouched.
            if let Err(err) = engine.prepare_image_units(entry_key, js, load) {
                return ModuleOutcome::ImageRejected(err);
            }
            if let Err(err) = engine.vm.restore_image(&accepted.image) {
                return ModuleOutcome::ImageRejected(err.to_string());
            }
            // The recorded calls are now history, not something to replay:
            // nothing will re-execute them, so they move into this run's log
            // and the sequence counter continues past them.
            ctx.adopt_replay_log_as_history();
            let delivered = engine.vm.json_to_value(&accepted.delivered);
            engine.vm.resolve_host_op(accepted.op_id, delivered);
            engine.finish_entry()
        }
        None => engine.run_entrypoint_graph_suspendable(
            entry_key,
            js,
            input,
            slot,
            fallback_export,
            load,
        ),
    };
    match outcome {
        Ok(chidori_js::EntryOutcome::Settled(value)) => ModuleOutcome::Done(Ok(value)),
        Ok(chidori_js::EntryOutcome::Suspended) => ModuleOutcome::Paused(
            engine
                .vm
                .suspended_effects
                .first()
                .map(|(_, _, text)| text.clone())
                .unwrap_or_else(|| crate::runtime::errors::PAUSE_MARKER.to_string()),
        ),
        Err(err) => ModuleOutcome::Done(Err(err)),
    }
}

/// The engine's module-load callback over a [`RunHost`]: `node:` shims and
/// vendored packages are pure string lookups resolved locally (identically
/// in-process and in the worker); only the disk-reading sibling resolution is
/// routed through `host.call("__module_load", …)`, so the isolate worker —
/// which has no filesystem role — brokers it to the parent. Shared by the run
/// path ([`run_module`]) and the warm-pool prewarm ([`prewarm_module_graph`])
/// so both walk the graph with byte-identical keys and sources.
pub(crate) fn host_module_loader(
    host: Rc<dyn RunHost>,
) -> impl FnMut(&str, &str) -> std::result::Result<(String, String), String> {
    move |specifier: &str, importer_key: &str| {
        if let Some(name) = specifier.strip_prefix("node:") {
            // Serve the shim by name under a stable synthetic key. The shim's own
            // `node:` imports (e.g. `node:buffer`) recurse through this same
            // branch; its body is plain JS.
            let src = crate::runtime::typescript::builtins::shim_source(name).ok_or_else(|| {
                format!(
                    "unsupported node: builtin '{specifier}' (imported from {importer_key}); \
                     the runtime shims the Node builtin module suite and this name is not \
                     part of it — see docs/package-management.md#compatibility"
                )
            })?;
            return Ok((format!("node:{name}"), src.to_string()));
        }
        // Vendored packages (react, react-dom/server, …): self-contained UMD
        // wrapped as an ES module. Served from the built-in registry so
        // `import React from 'react'` resolves without a node_modules install.
        if let Some(resolved) = crate::runtime::typescript::builtins::vendored_module(specifier) {
            return Ok(resolved);
        }
        let resolved = host.call(
            "__module_load",
            &serde_json::json!({ "specifier": specifier, "importer": importer_key }),
        )?;
        let key = resolved
            .get("key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "__module_load: response missing `key`".to_string())?;
        let src = resolved
            .get("source")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "__module_load: response missing `source`".to_string())?;
        Ok((key.to_string(), src.to_string()))
    }
}

/// Walk and compile (WITHOUT linking or evaluating) the module graph rooted at
/// `path`, brokering module loads through `host` exactly as a run would — so
/// this thread's script/module-compile caches are hot before a run
/// arrives. Used by the isolate worker's prewarm phase (`FromParent::Prewarm`).
///
/// Soundness needs no fingerprinting: every cache is keyed by the FULL source
/// (plus label), so a module that changes between prewarm and run simply
/// misses and is recompiled fresh — a stale prewarm can cost time, never
/// correctness. `prelude`, when given, is compiled (not evaluated) into the
/// same script cache [`chidori_js::Engine::eval_cached`] reads. Returns the
/// number of distinct modules compiled, entry included. Best-effort by
/// contract: a graph that fails to compile returns `Err`, which callers
/// report as diagnostics — the later run surfaces the real error properly.
pub(crate) fn prewarm_module_graph(
    path: &Path,
    source: &str,
    prelude: Option<&str>,
    host: Rc<dyn RunHost>,
) -> std::result::Result<usize, String> {
    if let Some(prelude) = prelude {
        let _ = chidori_js::compiler::compile_script_cached(prelude);
    }
    // The helper scripts every run evaluates verbatim (see `run_module_inner`).
    for script in [
        crate::runtime::typescript::helpers::CHIDORI_JS_HELPERS_SCRIPT,
        crate::runtime::typescript::helpers::FETCH_POLYFILL,
        crate::runtime::typescript::helpers::INPUT_SCHEMA_SCRIPT,
    ] {
        let _ = chidori_js::compiler::compile_script_cached(script);
    }
    prepare_module(path, source, TypeScriptImportPolicy::Node).map_err(|e| e.to_string())?;
    let js = source;
    let entry_key = path.to_string_lossy().to_string();
    let keys = Rc::new(std::cell::RefCell::new(std::collections::HashSet::from([
        entry_key.clone(),
    ])));
    let mut inner = host_module_loader(host);
    let keys_seen = keys.clone();
    let mut load = move |spec: &str, importer: &str| {
        let resolved = inner(spec, importer);
        if let Ok((key, _)) = &resolved {
            keys_seen.borrow_mut().insert(key.clone());
        }
        resolved
    };
    let mut engine = chidori_js::Engine::new();
    configure_engine(&mut engine);
    let result = engine.prepare_image_units(&entry_key, js, &mut load);
    // Return the prewarm engine's heap like every other engine teardown.
    engine.vm.dispose();
    result.map(|()| keys.borrow().len())
}

/// Resolve `specifier` from `importer_key` (relative for agent code, full
/// Node-style resolution for bare npm specifiers and node_modules-internal
/// imports), read the file, and produce ES module source — the host half of
/// the rust engine's module loader (the linker lives in `chidori-js`).
fn load_module_source(
    specifier: &str,
    importer_key: &str,
) -> std::result::Result<(String, String), String> {
    crate::runtime::typescript::loader::load_module_source(specifier, importer_key)
}

/// The synchronous `__chidori_*` natives the `node:` builtin shims and the
/// determinism prelude call inline. Paired with their declared arity.
const SYNC_NATIVE_NAMES: &[(&str, u32)] = &[
    ("__chidori_crypto_hash", 2),
    ("__chidori_crypto_hmac", 3),
    ("__chidori_crypto_random", 1),
    ("__chidori_fs_read", 1),
    ("__chidori_fs_write", 2),
    ("__chidori_fs_append", 2),
    ("__chidori_fs_exists", 1),
    ("__chidori_fs_readdir", 1),
    ("__chidori_fs_mkdir", 2),
    ("__chidori_fs_rm", 3),
    ("__chidori_fs_rename", 2),
    ("__chidori_fs_stat", 1),
    ("__chidori_zlib", 3),
    ("__chidori_note_capability", 1),
];

fn b64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn b64_decode(s: &str) -> std::result::Result<Vec<u8>, String> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| format!("invalid base64: {e}"))
}

fn crypto_policy_guard(policy: &RuntimePolicy) -> std::result::Result<(), String> {
    if policy.crypto == CryptoPolicy::Disabled {
        return Err("node:crypto is disabled by Chidori runtime policy (crypto=disabled)".into());
    }
    Ok(())
}

fn fs_policy_guard(policy: &RuntimePolicy) -> std::result::Result<(), String> {
    match policy.fs {
        FsPolicy::Captured => Ok(()),
        FsPolicy::Disabled => {
            Err("node:fs is disabled by Chidori runtime policy (fs=disabled)".into())
        }
        FsPolicy::Host => {
            Err("node:fs host-disk mode (fs=host) is not implemented in this runtime".into())
        }
    }
}

/// Captured randomness: the result is keyed by the call-log sequence and
/// recorded as a `crypto.random` `CallRecord` (unless `crypto=host`), so a
/// resumed run draws the identical bytes byte-for-byte on replay.
fn execute_captured_random(
    ctx: &RuntimeContext,
    policy: &RuntimePolicy,
    n: usize,
) -> std::result::Result<Vec<u8>, String> {
    use crate::runtime::capability::Capability;
    let seq = ctx.next_seq();
    match ctx.try_replay_checked(seq, "crypto.random", &serde_json::json!({ "n": n })) {
        Ok(Some(record)) => {
            ctx.note_capability(Capability::CryptoRandom, seq);
            let b64 = record
                .result
                .get("bytes")
                .and_then(|v| v.as_str())
                .ok_or("crypto replay record is missing bytes")?;
            return b64_decode(b64);
        }
        Ok(None) => {}
        Err(message) => return Err(message),
    }
    let bytes = match policy.crypto {
        CryptoPolicy::Seeded => {
            crate::runtime::crypto::seeded_bytes(&policy.deterministic_seed, seq, n)
        }
        CryptoPolicy::Captured | CryptoPolicy::Host => crate::runtime::crypto::random_bytes(n),
        CryptoPolicy::Disabled => return Err("node:crypto is disabled".into()),
    };
    if policy.crypto != CryptoPolicy::Host {
        ctx.record_call(crate::runtime::call_log::CallRecord {
            seq,
            parent_seq: None,
            function: "crypto.random".to_string(),
            args: serde_json::json!({ "n": n }),
            result: serde_json::json!({ "bytes": b64_encode(&bytes) }),
            duration_ms: 0,
            token_usage: None,
            timestamp: chrono::Utc::now(),
            error: None,
        });
    }
    ctx.note_capability(Capability::CryptoRandom, seq);
    Ok(bytes)
}

/// Build the `__chidori_*` sync-native dispatcher. Crypto hashing/HMAC are pure
/// and inline; randomness is captured through the call log; the VFS ops operate
/// on the snapshot-resident `RuntimeContext` filesystem — so a
/// `node:fs`/`node:crypto` agent records and replays deterministically.
pub(crate) fn build_sync_native_dispatch(
    ctx: RuntimeContext,
    policy: RuntimePolicy,
) -> Rc<dyn Fn(&str, &Value) -> std::result::Result<Value, String>> {
    use crate::runtime::capability::Capability;
    Rc::new(
        move |name: &str, args: &Value| -> std::result::Result<Value, String> {
            // Inside a live `chidori.step` callback (pure-compute contract,
            // docs/value-checkpoints.md), refuse the captured-effect natives
            // whose work would be skipped on replay: recorded randomness, VFS
            // mutation, and timer/microtask scheduling (the polyfills note a
            // capability at schedule time, so blocking that blocks them).
            // Hashing and VFS reads stay allowed — they record nothing and
            // mutate nothing, and the step's memoized result keeps replay
            // deterministic regardless.
            if matches!(
                name,
                "__chidori_crypto_random"
                    | "__chidori_fs_write"
                    | "__chidori_fs_append"
                    | "__chidori_fs_mkdir"
                    | "__chidori_fs_rm"
                    | "__chidori_fs_rename"
                    | "__chidori_note_capability"
            ) {
                if let Some(step) = ctx.active_step_name() {
                    return Err(format!(
                        "captured effects (randomness, fs writes, timers) are not allowed \
                         inside chidori.step(\"{step}\"): step callbacks must be pure, \
                         synchronous computation"
                    ));
                }
            }
            let str_arg = |i: usize| -> std::result::Result<String, String> {
                args.get(i)
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .ok_or_else(|| format!("{name}: argument {i} must be a string"))
            };
            let bool_arg = |i: usize| args.get(i).and_then(|v| v.as_bool()).unwrap_or(false);
            match name {
                "__chidori_crypto_hash" => {
                    crypto_policy_guard(&policy)?;
                    let alg = str_arg(0)?;
                    let data = b64_decode(&str_arg(1)?)?;
                    let digest =
                        crate::runtime::crypto::hash(&alg, &data).map_err(|e| e.to_string())?;
                    ctx.note_capability(Capability::CryptoHash, ctx.current_seq());
                    Ok(Value::String(b64_encode(&digest)))
                }
                "__chidori_crypto_hmac" => {
                    crypto_policy_guard(&policy)?;
                    let alg = str_arg(0)?;
                    let key = b64_decode(&str_arg(1)?)?;
                    let data = b64_decode(&str_arg(2)?)?;
                    let digest = crate::runtime::crypto::hmac(&alg, &key, &data)
                        .map_err(|e| e.to_string())?;
                    ctx.note_capability(Capability::CryptoHash, ctx.current_seq());
                    Ok(Value::String(b64_encode(&digest)))
                }
                "__chidori_crypto_random" => {
                    crypto_policy_guard(&policy)?;
                    let n = args
                        .get(0)
                        .and_then(|v| v.as_u64())
                        .ok_or("crypto random length must be a non-negative integer")?
                        as usize;
                    if n > 1_048_576 {
                        return Err(format!("crypto random length {n} exceeds the 1MiB cap"));
                    }
                    let bytes = execute_captured_random(&ctx, &policy, n)?;
                    Ok(Value::String(b64_encode(&bytes)))
                }
                "__chidori_fs_read" => {
                    fs_policy_guard(&policy)?;
                    let bytes = ctx.vfs_read(&str_arg(0)?)?;
                    Ok(Value::String(b64_encode(&bytes)))
                }
                "__chidori_fs_write" => {
                    fs_policy_guard(&policy)?;
                    let bytes = b64_decode(&str_arg(1)?)?;
                    ctx.vfs_write(&str_arg(0)?, bytes)?;
                    Ok(Value::Null)
                }
                "__chidori_fs_append" => {
                    fs_policy_guard(&policy)?;
                    let bytes = b64_decode(&str_arg(1)?)?;
                    ctx.vfs_append(&str_arg(0)?, &bytes)?;
                    Ok(Value::Null)
                }
                "__chidori_fs_exists" => {
                    fs_policy_guard(&policy)?;
                    Ok(Value::Bool(ctx.vfs_exists(&str_arg(0)?)))
                }
                "__chidori_fs_readdir" => {
                    fs_policy_guard(&policy)?;
                    let entries = ctx.vfs_readdir(&str_arg(0)?)?;
                    Ok(Value::Array(
                        entries.into_iter().map(Value::String).collect(),
                    ))
                }
                "__chidori_fs_mkdir" => {
                    fs_policy_guard(&policy)?;
                    ctx.vfs_mkdir(&str_arg(0)?, bool_arg(1))?;
                    Ok(Value::Null)
                }
                "__chidori_fs_rm" => {
                    fs_policy_guard(&policy)?;
                    ctx.vfs_remove(&str_arg(0)?, bool_arg(1), bool_arg(2))?;
                    Ok(Value::Null)
                }
                "__chidori_fs_rename" => {
                    fs_policy_guard(&policy)?;
                    ctx.vfs_rename(&str_arg(0)?, &str_arg(1)?)?;
                    Ok(Value::Null)
                }
                "__chidori_fs_stat" => {
                    fs_policy_guard(&policy)?;
                    ctx.vfs_stat(&str_arg(0)?)
                }
                "__chidori_zlib" => {
                    // Pure inline computation (like hashing): output is a
                    // function of (input, level) alone, so nothing is captured
                    // and no policy gates it.
                    let op = str_arg(0)?;
                    let data = b64_decode(&str_arg(1)?)?;
                    let level = args.get(2).and_then(|v| v.as_i64());
                    let out = crate::runtime::compress::zlib_op(&op, &data, level)?;
                    Ok(Value::String(b64_encode(&out)))
                }
                "__chidori_note_capability" => {
                    let cap = match str_arg(0)?.as_str() {
                        "timer" => Capability::Timer,
                        "microtask" => Capability::Microtask,
                        _ => return Ok(Value::Null),
                    };
                    ctx.note_capability(cap, ctx.current_seq());
                    Ok(Value::Null)
                }
                _ => Err(format!("unknown captured-effect native `{name}`")),
            }
        },
    )
}

/// `process`'s EventEmitter surface. Node code registers 'uncaughtException',
/// 'unhandledRejection', 'beforeExit' and friends on `process`, and callers
/// that emit into it (diagnostics_channel's subscriber-error path, for one)
/// need those listeners to actually run. The registry is a plain in-heap map
/// of arrays — no host state, no scheduling of its own, so it stays as
/// deterministic as the rest of the prelude. Emitting is synchronous and
/// ordered, matching Node; there is no 'newListener' meta-event and no
/// max-listeners warning, which `process` never relies on.
const PROCESS_EVENTS_JS: &str = r#"
(function () {
    const proc = globalThis.process;
    // Node's `process` and `globalThis` answer Object.prototype.toString with
    // their own tags ('[object process]' / '[object global]'); assert's
    // deep-equality relies on that to tell a copied lookalike from the real
    // thing. Non-enumerable, so Object.keys copies never carry it over.
    if (typeof Symbol === "function" && Symbol.toStringTag) {
        Object.defineProperty(proc, Symbol.toStringTag, {
            value: "process", enumerable: false, writable: false, configurable: true,
        });
        Object.defineProperty(globalThis, Symbol.toStringTag, {
            value: "global", enumerable: false, writable: false, configurable: true,
        });
    }
    const events = Object.create(null);
    const listOf = function (name) {
        const key = String(name);
        return events[key] || (events[key] = []);
    };
    proc.on = function (name, fn) {
        if (typeof fn !== "function") throw new TypeError("process listener must be a function");
        listOf(name).push(fn);
        return this;
    };
    proc.once = function (name, fn) {
        if (typeof fn !== "function") throw new TypeError("process listener must be a function");
        const self = this;
        const wrapper = function (...args) {
            self.off(name, wrapper);
            return fn.apply(self, args);
        };
        wrapper.listener = fn;
        return this.on(name, wrapper);
    };
    proc.off = function (name, fn) {
        const list = events[String(name)];
        if (list) {
            for (let i = 0; i < list.length; i++) {
                if (list[i] === fn || list[i].listener === fn) { list.splice(i, 1); break; }
            }
        }
        return this;
    };
    proc.removeAllListeners = function (name) {
        if (name === undefined) {
            for (const key of Object.keys(events)) delete events[key];
        } else {
            delete events[String(name)];
        }
        return this;
    };
    proc.prependListener = function (name, fn) {
        if (typeof fn !== "function") throw new TypeError("process listener must be a function");
        listOf(name).unshift(fn);
        return this;
    };
    proc.listeners = function (name) {
        const list = events[String(name)];
        return list ? list.slice() : [];
    };
    proc.rawListeners = proc.listeners;
    proc.listenerCount = function (name) {
        const list = events[String(name)];
        return list ? list.length : 0;
    };
    proc.eventNames = function () { return Object.keys(events); };
    proc.emit = function (name, ...args) {
        const list = events[String(name)];
        if (!list || list.length === 0) return false;
        for (const fn of list.slice()) fn.apply(this, args);
        return true;
    };
    proc.addListener = proc.on;
    proc.removeListener = proc.off;
    // Node's emitWarning (lib/internal/process/warning.js): the options-bag
    // and ctor overloads, string validation with Node's coded TypeErrors,
    // and 'warning' dispatch on the next tick — degrading to console.warn
    // without listeners, like Node's default stderr print.
    function warnArgType(name, expected, value) {
        let received;
        if (value === null || value === undefined) received = String(value);
        else if (typeof value === "function") received = "function " + value.name;
        else if (typeof value === "object") {
            received = value.constructor && value.constructor.name
                ? "an instance of " + value.constructor.name
                : "[Object: null prototype] {}";
        } else {
            let inspected = typeof value === "string" ? "'" + value + "'" : String(value);
            if (inspected.length > 28) inspected = inspected.slice(0, 25) + "...";
            received = "type " + typeof value + " (" + inspected + ")";
        }
        const err = new TypeError(
            'The "' + name + '" argument must be ' + expected + ". Received " + received);
        err.code = "ERR_INVALID_ARG_TYPE";
        return err;
    }
    proc.emitWarning = function (warning, type, code, ctor) {
        let detail;
        if (type !== null && typeof type === "object" && !Array.isArray(type)) {
            ctor = type.ctor;
            code = type.code;
            if (typeof type.detail === "string") detail = type.detail;
            type = type.type || "Warning";
        } else if (typeof type === "function") {
            ctor = type;
            code = undefined;
            type = "Warning";
        }
        if (type !== undefined && typeof type !== "string") {
            throw warnArgType("type", "of type string", type);
        }
        if (typeof code === "function") {
            ctor = code;
            code = undefined;
        } else if (code !== undefined && typeof code !== "string") {
            throw warnArgType("code", "of type string", code);
        }
        let w;
        if (typeof warning === "string") {
            w = new Error(warning);
            w.name = String(type || "Warning");
            if (code !== undefined) w.code = code;
            if (detail !== undefined) w.detail = detail;
            if (typeof Error.captureStackTrace === "function") {
                Error.captureStackTrace(w, ctor || proc.emitWarning);
            }
        } else if (warning instanceof Error) {
            w = warning;
        } else {
            throw warnArgType("warning", "an instance of Error or of type string", warning);
        }
        Promise.resolve().then(() => {
            if (proc.listenerCount("warning") > 0) {
                proc.emit("warning", w);
            } else if (globalThis.console && typeof globalThis.console.warn === "function") {
                globalThis.console.warn(w.name + ": " + w.message);
            }
        });
    };
})();
"#;

/// `process.allowedNodeEnvironmentFlags`: the frozen, Set-shaped view of the
/// flags Node accepts in `NODE_OPTIONS`. The list is a fixed constant (chidori
/// parses no command line), and the lookup rules are Node's: underscores fold
/// to dashes, a leading dash means "match the canonical spelling with any
/// `=value` suffix stripped", and a bare word matches the dash-stripped name.
/// The object is a real `Set` so `Set.prototype.add.call(…)` does not throw on
/// it, but every observable method is an own property reading the fixed list —
/// so mutating through the `Set` prototype can never surface a flag.
const PROCESS_ALLOWED_FLAGS_JS: &str = r#"
(function () {
    const flags = [
        "--abort-on-uncaught-exception", "--conditions", "--diagnostic-dir",
        "--disable-proto", "--dns-result-order", "--enable-source-maps",
        "--experimental-import-meta-resolve", "--experimental-json-modules",
        "--experimental-loader", "--experimental-modules",
        "--experimental-vm-modules", "--experimental-wasm-modules",
        "--force-context-aware", "--force-fips", "--frozen-intrinsics",
        "--heapsnapshot-near-heap-limit", "--heapsnapshot-signal",
        "--icu-data-dir", "--import", "--input-type", "--insecure-http-parser",
        "--max-http-header-size", "--napi-modules", "--no-deprecation",
        "--no-warnings", "--openssl-config", "--openssl-legacy-provider",
        "--pending-deprecation", "--perf-basic-prof",
        "--perf-basic-prof-only-functions", "--perf-prof",
        "--perf-prof-unwinding-info", "--preserve-symlinks",
        "--preserve-symlinks-main", "--prof-process", "--redirect-warnings",
        "--report-compact", "--report-dir", "--report-directory",
        "--report-filename", "--report-on-fatalerror", "--report-on-signal",
        "--report-signal", "--report-uncaught-exception", "--require",
        "--secure-heap", "--secure-heap-min", "--snapshot-blob",
        "--stack-trace-limit", "--test-only", "--throw-deprecation", "--title",
        "--tls-cipher-list", "--tls-keylog", "--tls-max-v1.2", "--tls-max-v1.3",
        "--tls-min-v1.0", "--tls-min-v1.1", "--tls-min-v1.2", "--tls-min-v1.3",
        "--trace-atomics-wait", "--trace-deprecation", "--trace-event-categories",
        "--trace-event-file-pattern", "--trace-events-enabled", "--trace-exit",
        "--trace-sigint", "--trace-sync-io", "--trace-tls", "--trace-uncaught",
        "--trace-warnings", "--track-heap-objects", "--unhandled-rejections",
        "--use-bundled-ca", "--use-largepages", "--use-openssl-ca",
        "--v8-pool-size", "--zero-fill-buffers", "-r",
    ];
    const bare = flags.map(function (flag) { return flag.replace(/^--?/, ""); });
    const iterable = new Set(flags);
    const values = function values() { return iterable.values(); };
    const set = new Set();
    Object.defineProperties(set, {
        has: {
            value: function has(key) {
                if (typeof key !== "string") return false;
                const folded = key.replace(/_/g, "-");
                if (/^--?/.test(folded)) {
                    return flags.indexOf(folded.replace(/=.*$/, "")) !== -1;
                }
                return bare.indexOf(folded) !== -1;
            },
        },
        add: { value: function add() { return this; } },
        delete: { value: function () { return false; } },
        clear: { value: function clear() {} },
        forEach: {
            value: function forEach(callback, thisArg) {
                for (const flag of flags) callback.call(thisArg, flag, flag, this);
            },
        },
        size: { get: function () { return flags.length; } },
        values: { value: values },
        keys: { value: values },
        entries: { value: function entries() { return iterable.entries(); } },
        [Symbol.iterator]: { value: values },
    });
    globalThis.process.allowedNodeEnvironmentFlags = Object.freeze(set);
})();
"#;

/// The determinism prelude installed on the rust engine before an agent runs:
/// the logical clock, `process.env`, UTF-8/base64 text primitives, the Web
/// Crypto subset, and the virtual timer queue. Date and `Math.random`
/// determinism are already native to `chidori-js`, so this installs no
/// Date/random shims.
pub(crate) fn rust_engine_prelude(policy: &RuntimePolicy) -> String {
    use crate::runtime::typescript::helpers::{
        chidori_agent_env_json, TEXT_ENCODING_POLYFILL, TIMER_DISABLED_POLYFILL,
        TIMER_VIRTUAL_POLYFILL, WEB_CRYPTO_POLYFILL, WEB_EVENTS_POLYFILL,
    };
    let mut out = String::new();
    out.push_str(
        "if (typeof globalThis.__chidori_now !== \"number\") globalThis.__chidori_now = 0;\n",
    );
    // `process` carries the standard Node surface packages probe for. Every
    // value is a fixed virtualized constant (mirroring the node:os shim) or a
    // pure in-heap operation, so nothing here leaks host state into a run.
    // `env` stays frozen; the object itself is mutable so Node idioms like
    // `process.exitCode = 1` don't throw in strict-mode ESM.
    let env_json = chidori_agent_env_json();
    out.push_str(&format!(
        r#"globalThis.process = {{
    env: Object.freeze({env_json}),
    argv: [], argv0: "chidori", execArgv: [], execPath: "/chidori",
    platform: "chidori", arch: "wasm32",
    version: "v0.0.0-chidori",
    versions: Object.freeze({{ node: "0.0.0-chidori", chidori: "1" }}),
    pid: 1, ppid: 0, title: "chidori",
    exitCode: undefined,
    nextTick: function (cb, ...args) {{
        if (typeof cb !== "function") throw new TypeError("process.nextTick callback must be a function");
        Promise.resolve().then(() => cb(...args));
    }},
    cwd: function () {{ return "/"; }},
    chdir: function () {{ throw new Error("process.chdir is not supported in the Chidori runtime (the VFS root is fixed)"); }},
    hrtime: Object.assign(
        function (prev) {{
            const ms = typeof globalThis.__chidori_now === "number" ? globalThis.__chidori_now : 0;
            let sec = Math.floor(ms / 1000);
            let nsec = Math.round((ms % 1000) * 1e6);
            if (prev) {{
                sec -= prev[0];
                nsec -= prev[1];
                if (nsec < 0) {{ sec -= 1; nsec += 1e9; }}
            }}
            return [sec, nsec];
        }},
        {{ bigint: function () {{
            const ms = typeof globalThis.__chidori_now === "number" ? globalThis.__chidori_now : 0;
            return typeof BigInt === "function" ? BigInt(Math.round(ms * 1e6)) : Math.round(ms * 1e6);
        }} }}
    ),
    uptime: function () {{
        return (typeof globalThis.__chidori_now === "number" ? globalThis.__chidori_now : 0) / 1000;
    }},
    memoryUsage: Object.assign(
        function () {{ return {{ rss: 0, heapTotal: 0, heapUsed: 0, external: 0, arrayBuffers: 0 }}; }},
        {{ rss: function () {{ return 0; }} }}
    ),
    emitWarning: function (warning) {{
        if (globalThis.console && typeof globalThis.console.warn === "function") {{
            globalThis.console.warn("Warning: " + (warning && warning.message ? warning.message : warning));
        }}
    }},
    exit: function (code) {{
        throw new Error("process.exit(" + (code === undefined ? "" : code) + ") is not supported in the Chidori runtime; return from the agent function instead");
    }},
    abort: function () {{ throw new Error("process.abort is not supported in the Chidori runtime"); }},
    kill: function () {{ throw new Error("process.kill is not supported in the Chidori runtime (no host processes are visible)"); }},
    stdout: {{ isTTY: false, write: function (s) {{ if (globalThis.console) globalThis.console.log(String(s).replace(/\n$/, "")); return true; }} }},
    stderr: {{ isTTY: false, write: function (s) {{ if (globalThis.console) globalThis.console.error(String(s).replace(/\n$/, "")); return true; }} }},
    stdin: null,
    features: Object.freeze({{}}),
    release: Object.freeze({{ name: "chidori" }}),
    getuid: function () {{ return -1; }},
    getgid: function () {{ return -1; }},
    umask: function () {{ return 0; }},
}};
"#
    ));
    out.push_str(PROCESS_EVENTS_JS);
    out.push_str(PROCESS_ALLOWED_FLAGS_JS);
    out.push_str(TEXT_ENCODING_POLYFILL);
    out.push_str(WEB_CRYPTO_POLYFILL);
    match policy.timers {
        TimerPolicy::Disabled => out.push_str(TIMER_DISABLED_POLYFILL),
        TimerPolicy::Virtual | TimerPolicy::Host => out.push_str(TIMER_VIRTUAL_POLYFILL),
    }
    // After timers: AbortSignal.timeout schedules on the virtual queue.
    out.push_str(WEB_EVENTS_POLYFILL);
    out
}

impl SnapshotCapableJsEngine for RustReplayEngine {
    fn snapshot(&mut self) -> Result<Vec<u8>> {
        let refs: Vec<&str> = self.effects.iter().map(|s| s.as_str()).collect();
        Ok(self.rt.to_blob(&refs))
    }

    fn restore(snapshot: &[u8]) -> Result<Self> {
        // Decode the self-describing blob to recover the effect names for
        // re-snapshotting, then rebuild the runtime. When the artifact carries
        // a usable VM image this costs O(live state); otherwise it replays the
        // journal to the frontier as it always has.
        let blob: chidori_js::replay::DurableBlob =
            serde_json::from_slice(snapshot).map_err(|e| anyhow::anyhow!(e))?;
        let effects = blob.effects.clone();
        let (rt, path) =
            ReplayRuntime::from_blob_reporting(snapshot).map_err(|e| anyhow::anyhow!(e))?;
        match &path {
            chidori_js::replay::RestorePath::Image => {
                tracing::debug!("durable resume restored from VM image (no replay)")
            }
            // An image that was written but declined is worth seeing: the
            // resume is still correct, just back to O(history).
            chidori_js::replay::RestorePath::Replay { reason: Some(why) } => {
                tracing::debug!(reason = %why, "VM image declined; resumed by journal replay")
            }
            chidori_js::replay::RestorePath::Replay { reason: None } => {}
        }
        Ok(RustReplayEngine { rt, effects })
    }

    fn resolve_host_promise(&mut self, id: HostOperationId, value: Value) -> Result<()> {
        self.rt
            .resolve_op(id.0, Ok(value))
            .map_err(|e| anyhow::anyhow!(e))
    }

    fn reject_host_promise(&mut self, id: HostOperationId, error: String) -> Result<()> {
        self.rt
            .resolve_op(id.0, Err(error))
            .map_err(|e| anyhow::anyhow!(e))
    }

    fn run_jobs_until_blocked(&mut self) -> Result<JsRunState> {
        match self
            .rt
            .run_until_blocked()
            .map_err(|e| anyhow::anyhow!(e))?
        {
            chidori_js::RunOutcome::Completed => Ok(JsRunState::Completed),
            chidori_js::RunOutcome::BlockedOnHost(id) => {
                Ok(JsRunState::BlockedOnHostOperation(HostOperationId(id)))
            }
        }
    }
}

#[cfg(test)]
mod frame_tests {
    use super::{js_exception_message, parse_stack_frame, read_project_source};

    #[test]
    fn parses_labeled_and_bare_and_node_frames() {
        let f = parse_stack_frame("    at validate (agent.ts:6:10)").unwrap();
        assert_eq!(
            (f.name, f.file, f.line, f.col),
            ("validate", Some("agent.ts"), 6, 10)
        );
        // A `node:` key contains its own colon — the file must survive intact.
        let n = parse_stack_frame("    at read (node:fs:3:5)").unwrap();
        assert_eq!(
            (n.name, n.file, n.line, n.col),
            ("read", Some("node:fs"), 3, 5)
        );
        // Unlabeled position (plain script / eval): file is None.
        let b = parse_stack_frame("    at f (3:1)").unwrap();
        assert_eq!((b.name, b.file, b.line, b.col), ("f", None, 3, 1));
        // A method-name with spaces (`get x`) keeps the whole name.
        let g = parse_stack_frame("    at get missing (c.ts:2:7)").unwrap();
        assert_eq!(g.name, "get missing");
        // Non-frame lines are rejected.
        assert!(parse_stack_frame("TypeError: boom").is_none());
        assert!(parse_stack_frame("    at nope").is_none());
    }

    #[test]
    fn single_line_error_strips_class_to_bare_message() {
        assert_eq!(
            js_exception_message("TypeError: x is not a function"),
            "JavaScript exception: x is not a function"
        );
        // A thrown non-Error string has no class prefix; it is framed verbatim.
        assert_eq!(
            js_exception_message("plain string"),
            "JavaScript exception: plain string"
        );
    }

    #[test]
    fn frame_carrying_error_keeps_class_name() {
        let framed = js_exception_message("TypeError: boom\n    at f (a.ts:1:1)");
        assert_eq!(
            framed,
            "JavaScript exception: TypeError: boom\n    at f (a.ts:1:1)"
        );
    }

    #[test]
    fn nested_framing_is_idempotent_not_double_prefixed() {
        // A tool/sub-agent error re-enters the awaiting engine wrapped as
        // `Error: JavaScript exception: <inner>` — collapse to one prefix,
        // frames preserved as-is.
        let nested = "Error: JavaScript exception: RangeError: division by zero\n\
                      \x20   at run (tools/divide.ts:7:23)\n\
                      \x20   at <anonymous> (agent.ts:2:5)";
        let out = js_exception_message(nested);
        assert_eq!(
            out,
            "JavaScript exception: RangeError: division by zero\n\
             \x20   at run (tools/divide.ts:7:23)\n\
             \x20   at <anonymous> (agent.ts:2:5)"
        );
        // Feeding the result back in is a fixed point.
        assert_eq!(js_exception_message(&out), out);
    }

    #[test]
    fn project_source_read_is_confined_to_the_project_root() {
        use super::set_display_project_root;
        // Establish an explicit root (thread-local; not cwd-dependent, so it
        // survives test-thread reuse) with one file inside it.
        let root = std::env::temp_dir().join(format!("chidori-confine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let inside = root.join("agent.ts");
        std::fs::write(&inside, "// hi\n").unwrap();
        set_display_project_root(root.canonicalize().unwrap());

        // A file inside the root resolves…
        assert_eq!(
            read_project_source(inside.to_str().unwrap()).as_deref(),
            Some("// hi\n")
        );
        // …but an absolute path escaping the root (an agent-spoofed frame) is
        // refused even though it exists and is readable.
        assert!(read_project_source("/etc/hostname").is_none());

        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;

    use crate::mcp::McpManager;
    use crate::policy::{PolicyCache, PolicyConfig};
    use crate::providers::ProviderRegistry;
    use crate::runtime::context::RuntimeContext;
    use crate::runtime::snapshot::RuntimePolicy;
    use crate::runtime::template::TemplateEngine;
    use crate::tools::ToolRegistry;

    /// A fully-wired runtime backend over `ctx`/`tools` with default providers,
    /// template engine, tokio runtime, policy, and MCP — enough to exercise the
    /// full effect dispatch in tests.
    /// A scripted provider for the defineTool loop: turn 1 requests the
    /// `lookup` tool, turn 2 answers. Also asserts the inline (import-defined)
    /// tool schema actually reached the provider request.
    struct ScriptedToolProvider {
        calls: std::sync::atomic::AtomicUsize,
        saw_inline_schema: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::providers::LlmProvider for ScriptedToolProvider {
        fn supports_model(&self, _model: &str) -> bool {
            true
        }
        async fn send(
            &self,
            request: &crate::providers::LlmRequest,
        ) -> anyhow::Result<crate::providers::LlmResponse> {
            use crate::providers::{ContentBlock, LlmResponse, ToolCall};
            if request.tools.iter().any(|t| t.name == "lookup") {
                self.saw_inline_schema
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let call_index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call_index == 0 {
                return Ok(LlmResponse {
                    content: String::new(),
                    blocks: vec![ContentBlock::ToolUse {
                        id: "call-1".to_string(),
                        name: "lookup".to_string(),
                        input: serde_json::json!({ "key": "answer" }),
                    }],
                    tool_calls: vec![ToolCall {
                        id: "call-1".to_string(),
                        name: "lookup".to_string(),
                        input: serde_json::json!({ "key": "answer" }),
                    }],
                    stop_reason: "tool_use".to_string(),
                    ..LlmResponse::default()
                });
            }
            Ok(LlmResponse {
                content: "the value is 42".to_string(),
                blocks: vec![ContentBlock::Text {
                    text: "the value is 42".to_string(),
                }],
                ..LlmResponse::default()
            })
        }
    }

    #[test]
    fn define_tool_import_pattern_runs_in_vm_and_journals() {
        // The standard-pattern alternative to the tools/ directory: a tool is
        // a plain object built with defineTool() (imported or defined inline),
        // whose `run` executes in the agent's own VM via the JS-side loop.
        // No registry, no magic directory, closures allowed.
        let ctx = RuntimeContext::new();
        let dir = std::env::temp_dir().join(format!("chidori-definetool-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            import { chidori, run, defineTool } from "chidori:agent";

            const seen: string[] = [];
            const lookup = defineTool({
                name: "lookup",
                description: "Look up a value by key.",
                parameters: {
                    type: "object",
                    properties: { key: { type: "string" } },
                    required: ["key"],
                },
                run: async (args: { key: string }) => {
                    seen.push(args.key); // closures over agent state work
                    await chidori.log("in-vm tool ran", { key: args.key });
                    return { value: 42 };
                },
            });

            run(async () => {
                const answer = await chidori.prompt("What is the value?", {
                    tools: [lookup],
                    maxTurns: 4,
                });
                return { answer, seen };
            });
        "#;
        std::fs::write(&path, src).unwrap();

        let saw_inline_schema = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut providers = ProviderRegistry::new();
        providers.register(Box::new(ScriptedToolProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            saw_inline_schema: saw_inline_schema.clone(),
        }));
        let backend = HostBindingBackend::for_runtime(
            ctx.clone(),
            Arc::new(providers),
            Arc::new(TemplateEngine::new(".")),
            Arc::new(tokio::runtime::Runtime::new().unwrap()),
            PolicyConfig::from_env(),
            Arc::new(StdMutex::new(PolicyCache::default())),
            RuntimePolicy::durable_default("rust-engine-test"),
            Arc::new(ToolRegistry::new()), // registry stays EMPTY — no directory tools
            Arc::new(McpManager::new()),
        );

        let output = run_agent(&path, src, &serde_json::json!({}), &backend).unwrap();
        assert_eq!(
            output,
            serde_json::json!({ "answer": "the value is 42", "seen": ["answer"] })
        );
        assert!(
            saw_inline_schema.load(std::sync::atomic::Ordering::SeqCst),
            "the defineTool schema reached the provider request"
        );

        let records = ctx.call_log().into_records();
        // Two respond turns journaled as prompts; the in-VM invocation as a
        // mark; the tool body's own log as an ordinary journaled effect.
        assert_eq!(
            records.iter().filter(|r| r.function == "prompt").count(),
            2,
            "records: {:?}",
            records
                .iter()
                .map(|r| r.function.as_str())
                .collect::<Vec<_>>()
        );
        assert!(records
            .iter()
            .any(|r| r.function == "mark" && r.args["label"] == "tool:lookup"));
        assert!(records
            .iter()
            .any(|r| r.function == "log" && r.args["fields"]["key"] == "answer"));
        // And NO host-side `tool` record: the body ran in the agent's VM.
        assert!(!records.iter().any(|r| r.function == "tool"));

        let _ = std::fs::remove_dir_all(dir);
    }

    fn test_backend(ctx: RuntimeContext, tools: Arc<ToolRegistry>) -> HostBindingBackend {
        HostBindingBackend::for_runtime(
            ctx,
            Arc::new(ProviderRegistry::new()),
            Arc::new(TemplateEngine::new(".")),
            Arc::new(tokio::runtime::Runtime::new().unwrap()),
            PolicyConfig::from_env(),
            Arc::new(StdMutex::new(PolicyCache::default())),
            RuntimePolicy::durable_default("rust-engine-test"),
            tools,
            Arc::new(McpManager::new()),
        )
    }

    /// An agent run via the isolate broker must produce byte-identical output and
    /// host-call records to the same agent run in-process. Exercises the three
    /// brokered surfaces at once: a `chidori.log` effect (async dispatch), a
    /// `node:crypto` hash (a `__chidori_*` captured native), and a sibling
    /// `./helper.ts` import (a brokered `__module_load`), plus the determinism
    /// prelude that `createHash` relies on. Runs the broker over an in-process
    /// `socketpair` so the real protocol/worker/parent loop are exercised without
    /// the cost (or flakiness) of spawning a subprocess.
    #[cfg(unix)]
    #[test]
    fn isolated_run_matches_in_process_byte_for_byte() {
        use std::os::unix::net::UnixStream;

        use crate::runtime::isolate::protocol::FromParent;
        use crate::runtime::isolate::supervisor::broker;

        let dir = std::env::temp_dir().join(format!("chidori-isolate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(
            dir.join("helper.ts"),
            "export function bump(n: number): number { return n + 1; }\n",
        )
        .unwrap();
        let src = r#"
            import { chidori, run } from "chidori:agent";
            import { bump } from "./helper.ts";
            import { createHash } from "node:crypto";
            run(async (input: { value: number }) => {
                await chidori.log("isolation parity check");
                const h = createHash("sha256").update("chidori").digest("hex");
                return { value: bump(input.value), hash: h };
            });
        "#;
        std::fs::write(&path, src).unwrap();
        let input = serde_json::json!({ "value": 41 });

        // Host calls are compared by (function, args) — the durable shape — rather
        // than the whole record, which carries non-semantic fields like sequence.
        let host_calls = |ctx: &RuntimeContext| -> Vec<(String, Value)> {
            ctx.call_log()
                .into_records()
                .into_iter()
                .map(|r| (r.function, r.args))
                .collect()
        };

        // 1) In-process baseline.
        let ctx_inproc = RuntimeContext::new();
        let backend_inproc = test_backend(ctx_inproc.clone(), Arc::new(ToolRegistry::new()));
        let out_inproc = run_agent(&path, src, &input, &backend_inproc).unwrap();

        // 2) Brokered run: a worker thread on one socket end, the parent broker on
        //    the other, with its own context so the two logs can be compared.
        let (parent_sock, child_sock) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let reader = child_sock.try_clone().unwrap();
            crate::runtime::isolate::worker::serve(reader, child_sock)
        });

        let ctx_brokered = RuntimeContext::new();
        let backend_brokered = test_backend(ctx_brokered.clone(), Arc::new(ToolRegistry::new()));
        let init = FromParent::Init {
            entry_path: path.to_string_lossy().into_owned(),
            entry_source: src.to_string(),
            fallback_export: "agent".to_string(),
            input: input.clone(),
            prelude: backend_brokered
                .runtime_policy()
                .map(|p| rust_engine_prelude(&p)),
            limits: crate::runtime::isolate::limits::ResourceLimits::default(),
        };
        let mut to_child = parent_sock.try_clone().unwrap();
        let mut from_child: UnixStream = parent_sock;
        let out_brokered = broker(&mut from_child, &mut to_child, &backend_brokered, init).unwrap();
        worker.join().unwrap().unwrap();

        // The whole point: identical output and identical host-call log.
        assert_eq!(
            out_brokered, out_inproc,
            "isolated output must match in-process"
        );
        assert_eq!(
            host_calls(&ctx_brokered),
            host_calls(&ctx_inproc),
            "isolated host-call log must match in-process"
        );
        // Sanity: the agent's compute (sibling import) and captured crypto landed.
        assert_eq!(out_brokered.get("value"), Some(&serde_json::json!(42)));
        assert!(out_brokered
            .get("hash")
            .and_then(|v| v.as_str())
            .is_some_and(|h| h.len() == 64));

        let _ = std::fs::remove_dir_all(dir);
    }

    /// A run on a PREWARMED worker (the warm pool's `Prewarm` → `Warmed` →
    /// `Init` sequence) must be byte-identical — output and host-call log — to
    /// the same run on a cold worker and in-process. Exercises the worker's
    /// prewarm phase (graph compile via brokered `__module_load`), the parked
    /// hand-off, and the run itself, over an in-process socketpair.
    #[cfg(unix)]
    #[test]
    fn prewarmed_isolated_run_matches_in_process_byte_for_byte() {
        use std::os::unix::net::UnixStream;

        use crate::runtime::isolate::protocol::FromParent;
        use crate::runtime::isolate::supervisor::{broker_after_init, prewarm_exchange};

        let dir = std::env::temp_dir().join(format!("chidori-prewarm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(
            dir.join("helper.ts"),
            "export function bump(n: number): number { return n + 1; }\n",
        )
        .unwrap();
        let src = r#"
            import { chidori, run } from "chidori:agent";
            import { bump } from "./helper.ts";
            import { createHash } from "node:crypto";
            run(async (input: { value: number }) => {
                await chidori.log("prewarm parity check");
                const h = createHash("sha256").update("chidori").digest("hex");
                return { value: bump(input.value), hash: h };
            });
        "#;
        std::fs::write(&path, src).unwrap();
        let input = serde_json::json!({ "value": 41 });

        let host_calls = |ctx: &RuntimeContext| -> Vec<(String, Value)> {
            ctx.call_log()
                .into_records()
                .into_iter()
                .map(|r| (r.function, r.args))
                .collect()
        };

        // 1) In-process baseline.
        let ctx_inproc = RuntimeContext::new();
        let backend_inproc = test_backend(ctx_inproc.clone(), Arc::new(ToolRegistry::new()));
        let out_inproc = run_agent(&path, src, &input, &backend_inproc).unwrap();

        // 2) Prewarmed brokered run.
        let (parent_sock, child_sock) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let reader = child_sock.try_clone().unwrap();
            crate::runtime::isolate::worker::serve(reader, child_sock)
        });

        let ctx_warm = RuntimeContext::new();
        let backend_warm = test_backend(ctx_warm.clone(), Arc::new(ToolRegistry::new()));
        let prelude = backend_warm
            .runtime_policy()
            .map(|p| rust_engine_prelude(&p));
        let mut to_child = parent_sock.try_clone().unwrap();
        let mut from_child: UnixStream = parent_sock;
        let modules = prewarm_exchange(
            &mut from_child,
            &mut to_child,
            FromParent::Prewarm {
                entry_path: path.to_string_lossy().into_owned(),
                entry_source: src.to_string(),
                prelude: prelude.clone(),
                limits: crate::runtime::isolate::limits::ResourceLimits::default(),
            },
        )
        .unwrap();
        // Entry + helper + node:crypto and whatever the crypto shim pulls in.
        assert!(
            modules >= 3,
            "prewarm compiled the graph: {modules} modules"
        );

        let init = FromParent::Init {
            entry_path: path.to_string_lossy().into_owned(),
            entry_source: src.to_string(),
            fallback_export: "agent".to_string(),
            input: input.clone(),
            prelude,
            limits: crate::runtime::isolate::limits::ResourceLimits::default(),
        };
        crate::runtime::isolate::protocol::write_frame(&mut to_child, &init).unwrap();
        let out_warm = broker_after_init(&mut from_child, &mut to_child, &backend_warm).unwrap();
        worker.join().unwrap().unwrap();

        assert_eq!(
            out_warm, out_inproc,
            "prewarmed output must match in-process"
        );
        assert_eq!(
            host_calls(&ctx_warm),
            host_calls(&ctx_inproc),
            "prewarmed host-call log must match in-process"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// A module edited between prewarm and run must NOT be served stale: the
    /// compile caches are keyed by full source, so the run's brokered load of
    /// the new source misses the prewarmed artifact and recompiles fresh.
    #[cfg(unix)]
    #[test]
    fn prewarm_never_serves_a_stale_module() {
        use std::os::unix::net::UnixStream;

        use crate::runtime::isolate::protocol::FromParent;
        use crate::runtime::isolate::supervisor::{broker_after_init, prewarm_exchange};

        let dir = std::env::temp_dir().join(format!("chidori-stale-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let helper = dir.join("helper.ts");
        std::fs::write(
            &helper,
            "export function bump(n: number): number { return n + 1; }\n",
        )
        .unwrap();
        let src = r#"
            import { run } from "chidori:agent";
            import { bump } from "./helper.ts";
            run(async (input: { value: number }) => ({ value: bump(input.value) }));
        "#;
        std::fs::write(&path, src).unwrap();

        let (parent_sock, child_sock) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let reader = child_sock.try_clone().unwrap();
            crate::runtime::isolate::worker::serve(reader, child_sock)
        });

        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx, Arc::new(ToolRegistry::new()));
        let prelude = backend.runtime_policy().map(|p| rust_engine_prelude(&p));
        let mut to_child = parent_sock.try_clone().unwrap();
        let mut from_child: UnixStream = parent_sock;
        prewarm_exchange(
            &mut from_child,
            &mut to_child,
            FromParent::Prewarm {
                entry_path: path.to_string_lossy().into_owned(),
                entry_source: src.to_string(),
                prelude: prelude.clone(),
                limits: crate::runtime::isolate::limits::ResourceLimits::default(),
            },
        )
        .unwrap();

        // Edit the helper AFTER the prewarm compiled it.
        std::fs::write(
            &helper,
            "export function bump(n: number): number { return n + 100; }\n",
        )
        .unwrap();

        let init = FromParent::Init {
            entry_path: path.to_string_lossy().into_owned(),
            entry_source: src.to_string(),
            fallback_export: "agent".to_string(),
            input: serde_json::json!({ "value": 1 }),
            prelude,
            limits: crate::runtime::isolate::limits::ResourceLimits::default(),
        };
        crate::runtime::isolate::protocol::write_frame(&mut to_child, &init).unwrap();
        let out = broker_after_init(&mut from_child, &mut to_child, &backend).unwrap();
        worker.join().unwrap().unwrap();

        assert_eq!(
            out,
            serde_json::json!({ "value": 101 }),
            "the run must see the edited helper, not the prewarmed one"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uncaught_exception_frames_carry_original_source_positions() {
        let dir = std::env::temp_dir().join(format!("chidori-frames-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        // The interface block only exists in the original TypeScript — the
        // frames must still point at the original lines (validate's throw on
        // 7, lookup's call on 11) with NO remapping: the engine executes the
        // TypeScript directly, so its frames are original positions.
        let src = "import { chidori, run } from \"chidori:agent\";\n\
                   interface Row {\n\
                   \x20 id: string;\n\
                   }\n\n\
                   function validate(row: Row): Row {\n\
                   \x20 throw new TypeError(\"bad row: \" + row.id);\n\
                   }\n\n\
                   function lookup(row: Row): Row {\n\
                   \x20 return validate(row);\n\
                   }\n\n\
                   run(async () => lookup({ id: \"x\" }));\n";
        std::fs::write(&path, src).unwrap();

        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx, Arc::new(ToolRegistry::new()));
        let err = run_agent(&path, src, &serde_json::json!({}), &backend)
            .unwrap_err()
            .to_string();
        // Confine snippet reads to this run's temp dir, as the CLI confines to
        // the agent's workspace root.
        super::set_display_project_root(dir.clone());

        assert!(
            err.starts_with("JavaScript exception: TypeError: bad row: x"),
            "frame-carrying errors keep the class name: {err}"
        );
        let path_str = path.to_string_lossy();
        // Both frames name the agent file.
        assert!(
            err.contains(&format!("at validate ({path_str}:")),
            "innermost frame is labeled with its module: {err}"
        );
        assert!(
            err.contains(&format!("at lookup ({path_str}:")),
            "caller frame is labeled too: {err}"
        );

        // Both frames sit on their original lines straight out of the engine
        // — the throw statement (7) for the innermost frame and the call site
        // (11) for its caller, past the interface block.
        let remapped = &err;
        assert!(
            remapped.contains(&format!("at validate ({path_str}:7:")),
            "innermost frame remaps to the original throw line: {remapped}"
        );
        assert!(
            remapped.contains(&format!("at lookup ({path_str}:11:")),
            "caller frame remaps to its original call-site line: {remapped}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn policy_denied_effect_frame_anchors_at_the_gated_call_not_run() {
        // Critique E3 regression (experiments/critique/RESULTS.md): the
        // policy-denial error used to anchor at `run(` — the handler's
        // definition line — instead of the gated call. Unlike a plain JS
        // throw, the denial is raised by the HOST binding (an `Err(String)`
        // crossing back into the VM mid-await), so this pins the one path
        // where the frame position must come from the per-op position table
        // at the awaiting call site rather than the proto's definition site.
        let dir = std::env::temp_dir().join(format!("chidori-policy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        // `run(` sits on line 3; the gated `fetch(...)` call (which routes
        // through the policy-checked `__chidori_http` host op) on line 4.
        let src = "import { chidori, run } from \"chidori:agent\";\n\n\
                   run(async () => {\n\
                   \x20 const res = await fetch(\"https://denied.test/\");\n\
                   \x20 return res.status;\n\
                   });\n";
        std::fs::write(&path, src).unwrap();

        let policy = PolicyConfig {
            rules: vec![crate::policy::PolicyRule {
                target: "http".to_string(),
                decision: crate::policy::Decision::NeverAllow,
                match_args: None,
                reason: Some("network disabled in this test".to_string()),
            }],
            ..PolicyConfig::default()
        };
        let backend = HostBindingBackend::for_runtime(
            RuntimeContext::new(),
            Arc::new(ProviderRegistry::new()),
            Arc::new(TemplateEngine::new(".")),
            Arc::new(tokio::runtime::Runtime::new().unwrap()),
            Arc::new(policy),
            Arc::new(StdMutex::new(PolicyCache::default())),
            RuntimePolicy::durable_default("rust-engine-test"),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpManager::new()),
        );

        let err = run_agent(&path, src, &serde_json::json!({}), &backend)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("policy: `http` denied"),
            "the denial names the gated target: {err}"
        );

        // Frames are original-TypeScript positions, straight from the engine:
        // the handler frame must land on the gated call (line 4), not the
        // `run(` line (line 3).
        super::set_display_project_root(dir.clone());
        let remapped = &err;
        let path_str = path.to_string_lossy();
        assert!(
            remapped.contains(&format!("at <anonymous> ({path_str}:4:")),
            "handler frame anchors at the gated fetch call: {remapped}"
        );
        assert!(
            !remapped.contains(&format!("({path_str}:3:")),
            "no frame anchors at the run( line: {remapped}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_tool_error_frame_anchors_at_the_prompt_call() {
        // Round-3 consumer review finding: `prompt({tools: ["missing"]})`
        // failed with "Unknown tool ..." whose frame pointed at the NEXT
        // await after the prompt (a `chidori.log` ten lines below), not the
        // prompt call itself. Same contract as the policy-denial test above:
        // a host-binding failure must anchor at the awaiting call site.
        let dir =
            std::env::temp_dir().join(format!("chidori-unknown-tool-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        // The exact consumer shape that misattributed: a MULTI-LINE prompt
        // call inside a for-loop, with a decoy `chidori.log` after it. The
        // failing `await chidori.prompt(` sits on line 5; the decoy log on
        // line 10. (A single-line prompt anchored correctly all along — the
        // loop + multi-line argument span is what pushed the frame onto the
        // next await.)
        let src = "import { chidori, run } from \"chidori:agent\";\n\n\
                   run(async () => {\n\
                   \x20 for (const theme of [\"a\", \"b\"]) {\n\
                   \x20   const s = await chidori.prompt(\n\
                   \x20     `investigate ${theme}` +\n\
                   \x20       `across multiple lines`,\n\
                   \x20     { tools: [\"missing_tool\"], maxTurns: 8 },\n\
                   \x20   );\n\
                   \x20   await chidori.log(\"after\", { theme, s });\n\
                   \x20 }\n\
                   \x20 return null;\n\
                   });\n";
        std::fs::write(&path, src).unwrap();

        let backend = HostBindingBackend::for_runtime(
            RuntimeContext::new(),
            Arc::new(ProviderRegistry::new()),
            Arc::new(TemplateEngine::new(".")),
            Arc::new(tokio::runtime::Runtime::new().unwrap()),
            Arc::new(PolicyConfig::default()),
            Arc::new(StdMutex::new(PolicyCache::default())),
            RuntimePolicy::durable_default("rust-engine-test"),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpManager::new()),
        );

        let err = run_agent(&path, src, &serde_json::json!({}), &backend)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Unknown tool"),
            "the failure names the missing tool: {err}"
        );

        super::set_display_project_root(dir.clone());
        let remapped = &err;
        let path_str = path.to_string_lossy();
        assert!(
            remapped.contains(&format!("at <anonymous> ({path_str}:5:")),
            "frame anchors at the failing prompt call (line 5): {remapped}"
        );
        assert!(
            !remapped.contains(&format!("({path_str}:10:")),
            "no frame anchors at the unrelated chidori.log call (line 10): {remapped}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_agent_executes_ts_through_rust_engine_and_records_host_calls() {
        // A single-file TS agent that does JS work (a nested function call) and a
        // chidori.log host effect, then returns a value derived from its input.
        let ctx = RuntimeContext::new();
        let dir = std::env::temp_dir().join(format!("chidori-rust-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            export async function agent(input: { value: number }) {
                function double(x: number) { return x * 2; }
                chidori.log("hello from the rust engine");
                return { value: double(input.value) };
            }
        "#;
        std::fs::write(&path, src).unwrap();

        let tools = Arc::new(ToolRegistry::new());
        let backend = test_backend(ctx.clone(), tools);
        let output = run_agent(&path, src, &serde_json::json!({ "value": 21 }), &backend).unwrap();
        assert_eq!(output, serde_json::json!({ "value": 42 }));

        // The host effect flowed through host_core → the RuntimeContext call log,
        // so durability + host-call spans work.
        let records = ctx.call_log().into_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].function, "log");
        assert_eq!(
            records[0].args,
            serde_json::json!({ "message": "hello from the rust engine" })
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_agent_supports_run_entrypoint_and_import_convention() {
        // The current convention: `import { chidori, run } from "chidori:agent"` (the
        // import is stripped, both resolve to globals) and `run(handler)` as the
        // entrypoint — no second `chidori` param, no magic `agent` export.
        let ctx = RuntimeContext::new();
        let dir = std::env::temp_dir().join(format!("chidori-rust-run-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            import { chidori, run } from "chidori:agent";
            run(async (input: { value: number }) => {
                await chidori.log("via run() entrypoint");
                return { value: input.value + 1 };
            });
        "#;
        std::fs::write(&path, src).unwrap();

        let tools = Arc::new(ToolRegistry::new());
        let backend = test_backend(ctx.clone(), tools);
        let output = run_agent(&path, src, &serde_json::json!({ "value": 41 }), &backend).unwrap();
        assert_eq!(output, serde_json::json!({ "value": 42 }));

        let records = ctx.call_log().into_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].function, "log");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_input_schema_json_schema_rejects_and_accepts() {
        // `run(handler, { inputSchema })` with a plain JSON Schema: a
        // malformed input fails as an InputValidationError before the handler
        // (or any host call) executes; a valid input runs normally.
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-schema-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            import { chidori, run } from "chidori:agent";
            run(async (input: { topic: string }) => {
                await chidori.log("ran");
                return { topic: input.topic };
            }, {
                inputSchema: {
                    type: "object",
                    properties: { topic: { type: "string", minLength: 1 } },
                    required: ["topic"],
                },
            });
        "#;
        std::fs::write(&path, src).unwrap();

        // Missing required field: refused, no host call recorded.
        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx.clone(), Arc::new(ToolRegistry::new()));
        let err = run_agent(&path, src, &serde_json::json!({}), &backend).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("InputValidationError:") && text.contains("topic: required"),
            "expected an input-validation refusal, got: {text}"
        );
        assert_eq!(ctx.call_log().into_records().len(), 0);

        // Wrong type is named field-by-field.
        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx.clone(), Arc::new(ToolRegistry::new()));
        let err = run_agent(&path, src, &serde_json::json!({ "topic": 7 }), &backend).unwrap_err();
        assert!(format!("{err:#}").contains("topic: expected string, got integer"));

        // Valid input runs the handler.
        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx.clone(), Arc::new(ToolRegistry::new()));
        let output =
            run_agent(&path, src, &serde_json::json!({ "topic": "ok" }), &backend).unwrap();
        assert_eq!(output, serde_json::json!({ "topic": "ok" }));
        assert_eq!(ctx.call_log().into_records().len(), 1);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_input_schema_additional_properties_false_works_without_properties() {
        // `additionalProperties: false` must reject unexpected keys even when
        // the schema declares no `properties` map (a common strict-input
        // pattern) — JSON Schema semantics, not a silent accept-all.
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-addprops-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            import { run } from "chidori:agent";
            run(async (input) => ({ ok: true }), {
                inputSchema: { type: "object", required: ["id"], additionalProperties: false },
            });
        "#;
        std::fs::write(&path, src).unwrap();

        let backend = test_backend(RuntimeContext::new(), Arc::new(ToolRegistry::new()));
        let err = run_agent(
            &path,
            src,
            &serde_json::json!({ "id": 1, "admin": true }),
            &backend,
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("admin: unexpected property"),
            "expected the unexpected-property issue, got: {text}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_input_schema_standard_schema_validates_and_replaces_input() {
        // A Standard Schema validator (`~standard.validate`): its issues
        // refuse the run, and its validated value — defaults applied —
        // replaces the input the handler sees.
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-stdschema-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            import { run } from "chidori:agent";
            const schema = {
                "~standard": {
                    version: 1,
                    vendor: "test",
                    validate(value: any) {
                        if (typeof value?.n !== "number") {
                            return { issues: [{ message: "n must be a number", path: ["n"] }] };
                        }
                        return { value: { n: value.n, label: value.label ?? "default" } };
                    },
                },
            };
            run(async (input: { n: number; label: string }) => {
                return { n: input.n, label: input.label };
            }, { inputSchema: schema });
        "#;
        std::fs::write(&path, src).unwrap();

        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx.clone(), Arc::new(ToolRegistry::new()));
        let err = run_agent(&path, src, &serde_json::json!({ "n": "x" }), &backend).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("InputValidationError:") && text.contains("n must be a number (at n)"),
            "expected the standard-schema issue, got: {text}"
        );

        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx.clone(), Arc::new(ToolRegistry::new()));
        let output = run_agent(&path, src, &serde_json::json!({ "n": 2 }), &backend).unwrap();
        assert_eq!(output, serde_json::json!({ "n": 2, "label": "default" }));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compensation_register_journals_the_inverse_action() {
        // `chidori.compensation.register(name, agent, input)` journals one
        // durable `compensation` record — validated (the agent module must
        // exist) but performing no side effect at registration time.
        let ctx = RuntimeContext::new();
        let dir = std::env::temp_dir().join(format!("chidori-rust-comp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("comp")).unwrap();
        std::fs::write(
            dir.join("comp").join("deprovision.ts"),
            "export async function agent() { return { undone: true }; }\n",
        )
        .unwrap();
        let path = dir.join("agent.ts");
        // The test backend's template base dir is the process CWD, so the
        // valid registration uses the module's absolute path (real runs
        // resolve relative paths against the project root).
        let comp_path = dir.join("comp").join("deprovision.ts");
        let src = r#"
            import { chidori, run } from "chidori:agent";
            run(async () => {
                const receipt = await chidori.compensation.register(
                    "deprovision", "__COMP__", { serverId: 7 });
                try {
                    await chidori.compensation.register("ghost", "comp/missing.ts");
                    return { receipt, ghost: "registered" };
                } catch (e) {
                    return { receipt, ghost: String(e && e.message || e) };
                }
            });
        "#
        .replace("__COMP__", &comp_path.to_string_lossy());
        std::fs::write(&path, &src).unwrap();

        let backend = test_backend(ctx.clone(), Arc::new(ToolRegistry::new()));
        let output = run_agent(&path, &src, &serde_json::json!({}), &backend).unwrap();
        assert_eq!(output["receipt"], serde_json::json!({ "registered": true }));
        assert!(
            output["ghost"]
                .as_str()
                .unwrap_or_default()
                .contains("agent module not found"),
            "expected a missing-module refusal, got: {}",
            output["ghost"]
        );

        let records = ctx.call_log().into_records();
        let pending = crate::runtime::compensation::pending_compensations(&records);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].name, "deprovision");
        assert_eq!(pending[0].agent, comp_path.to_string_lossy());
        assert_eq!(pending[0].input, serde_json::json!({ "serverId": 7 }));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_agent_wires_template_checkpoint_and_memory_effects() {
        // Effects beyond log/input/tool now route through the shared host backend
        // on the rust engine: minijinja templates, durable checkpoints, and the
        // memory store all flow through the same `host_core` machinery + call log.
        let ctx = RuntimeContext::new();
        let dir = std::env::temp_dir().join(format!("chidori-rust-fx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let ns = format!("rust-fx-{}", uuid::Uuid::new_v4());
        // `__NS__` is substituted (not format!) so the `{{ name }}` minijinja
        // braces and TS object braces stay literal.
        let src = r#"
            export async function agent(input: { name: string }) {
                await chidori.mark("start", { n: 1 });
                const greeting = await chidori.template("Hello {{ name }}", { name: input.name });
                await chidori.memory.set("greeting", greeting, { namespace: "__NS__" });
                const back = await chidori.memory.get("greeting", { namespace: "__NS__" });
                return { greeting, back };
            }
        "#
        .replace("__NS__", &ns);
        std::fs::write(&path, &src).unwrap();

        let tools = Arc::new(ToolRegistry::new());
        let backend = test_backend(ctx.clone(), tools);
        let output = run_agent(
            &path,
            &src,
            &serde_json::json!({ "name": "world" }),
            &backend,
        )
        .unwrap();
        assert_eq!(
            output,
            serde_json::json!({ "greeting": "Hello world", "back": "Hello world" })
        );

        let records = ctx.call_log().into_records();
        let fns: Vec<&str> = records.iter().map(|r| r.function.as_str()).collect();
        assert!(fns.contains(&"mark"), "missing mark: {fns:?}");
        assert!(fns.contains(&"template"), "missing template: {fns:?}");
        assert_eq!(
            fns.iter().filter(|f| **f == "memory").count(),
            2,
            "expected two memory calls: {fns:?}"
        );

        let _ = std::fs::remove_file(format!(".chidori/memory/{ns}.json"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_agent_exposes_chidori_js_sdk_helpers() {
        // The JS-level SDK sugar (tryCall/retry/parallel + memory.set/get/delete/
        // clear) is loaded from CHIDORI_JS_HELPERS_SCRIPT and installed after
        // the native host object. The agent below never defines
        // these itself, so it only passes if the engine layered them on — a
        // regression guard for `chidori.util.retry`/`chidori.util.parallel`
        // calls, which otherwise hit "undefined is not a function".
        let ctx = RuntimeContext::new();
        let dir = std::env::temp_dir().join(format!("chidori-rust-sdk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            export async function agent() {
                let attempts = 0;
                const value = await chidori.util.retry(async () => {
                    attempts += 1;
                    if (attempts < 2) throw new Error("flaky");
                    return 42;
                }, { attempts: 3 });
                const par = await chidori.util.parallel([
                    async () => "a",
                    async () => "b",
                ], { concurrency: 2 });
                // Promise.all idiom: promises and plain values are accepted
                // alongside thunks instead of throwing "must be a function".
                const parMixed = await chidori.util.parallel([
                    Promise.resolve("p"),
                    "v",
                    async () => "t",
                ]);
                const caught = await chidori.util.tryCall(async () => { throw new Error("boom"); });
                return {
                    value,
                    attempts,
                    par,
                    parMixed,
                    caughtOk: caught.ok,
                    memorySet: typeof chidori.memory.set,
                };
            }
        "#;
        std::fs::write(&path, src).unwrap();

        let tools = Arc::new(ToolRegistry::new());
        let backend = test_backend(ctx.clone(), tools);
        let output = run_agent(&path, src, &serde_json::json!({}), &backend).unwrap();
        assert_eq!(
            output,
            serde_json::json!({
                "value": 42,
                "attempts": 2,
                "par": ["a", "b"],
                "parMixed": ["p", "v", "t"],
                "caughtOk": false,
                "memorySet": "function",
            })
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// A provider that answers each call with the next canned response and
    /// captures every request, so context tests can assert both the answers
    /// and the cache layout on the wire.
    struct SequenceProvider {
        responses: Vec<String>,
        calls: std::sync::atomic::AtomicUsize,
        requests: Arc<StdMutex<Vec<crate::providers::LlmRequest>>>,
    }

    #[async_trait::async_trait]
    impl crate::providers::LlmProvider for SequenceProvider {
        fn supports_model(&self, _model: &str) -> bool {
            true
        }

        async fn send(
            &self,
            request: &crate::providers::LlmRequest,
        ) -> anyhow::Result<crate::providers::LlmResponse> {
            self.requests.lock().unwrap().push(request.clone());
            let index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let content = self
                .responses
                .get(index)
                .cloned()
                .unwrap_or_else(|| "out of responses".to_string());
            Ok(crate::providers::LlmResponse {
                content: content.clone(),
                blocks: vec![crate::providers::ContentBlock::Text { text: content }],
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_tokens: if index == 0 { 100 } else { 0 },
                cache_read_tokens: if index == 0 { 0 } else { 100 },
                ..crate::providers::LlmResponse::default()
            })
        }
    }

    /// A provider that returns one fixed response and counts how many live
    /// calls it received — used to prove replay short-circuits prior turns.
    struct CountingProvider {
        response: String,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl crate::providers::LlmProvider for CountingProvider {
        fn supports_model(&self, _model: &str) -> bool {
            true
        }

        async fn send(
            &self,
            _request: &crate::providers::LlmRequest,
        ) -> anyhow::Result<crate::providers::LlmResponse> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::providers::LlmResponse {
                content: self.response.clone(),
                blocks: vec![crate::providers::ContentBlock::Text {
                    text: self.response.clone(),
                }],
                ..crate::providers::LlmResponse::default()
            })
        }
    }

    /// Serializes the prompt-issuing context tests against the local
    /// prompt-cache test: `CHIDORI_PROMPT_CACHE_DIR` is process-global, and
    /// the two CONTEXT_AGENT_SRC tests send byte-identical requests — run
    /// concurrently with the cache enabled, one could be served from entries
    /// the other stored and break its provider call-count assertions.
    static PROMPT_ENV_LOCK: StdMutex<()> = StdMutex::new(());

    fn context_test_backend(
        ctx: RuntimeContext,
        providers: crate::providers::ProviderRegistry,
    ) -> HostBindingBackend {
        HostBindingBackend::for_runtime(
            ctx,
            Arc::new(providers),
            Arc::new(TemplateEngine::new(".")),
            Arc::new(tokio::runtime::Runtime::new().unwrap()),
            PolicyConfig::from_env(),
            Arc::new(StdMutex::new(PolicyCache::default())),
            RuntimePolicy::durable_default("rust-engine-test"),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpManager::new()),
        )
    }

    const CONTEXT_AGENT_SRC: &str = r#"
        export async function agent(input: { questions: string[] }) {
            const base = chidori.context()
                .system("You are a policy analyst.")
                .doc("corpus", "Section 1: chidori agents are durable.")
                .cacheBreakpoint("5m");
            const baseDigest = base.digest();
            const forkA = base.user("a");
            const forkB = base.user("b");
            let ctx = base;
            const answers: string[] = [];
            for (const q of input.questions) {
                ctx = ctx.user(q);
                const r = await ctx.prompt({ model: "test-model" });
                ctx = r.context;
                answers.push(r.text);
            }
            return {
                answers,
                digestLen: baseDigest.length,
                baseDigestStable: base.digest() === baseDigest,
                forkDigestsDiffer: forkA.digest() !== forkB.digest(),
                hasTokenEstimate: ctx.estimateTokens() > 0,
            };
        }
    "#;

    #[test]
    fn context_builder_composes_multi_turn_prompts_with_cache_layout() {
        let _env = PROMPT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = RuntimeContext::new();
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-context-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(&path, CONTEXT_AGENT_SRC).unwrap();

        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut providers = crate::providers::ProviderRegistry::new();
        providers.register(Box::new(SequenceProvider {
            responses: vec!["answer one".to_string(), "answer two".to_string()],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::clone(&requests),
        }));
        let backend = context_test_backend(ctx.clone(), providers);
        let output = run_agent(
            &path,
            CONTEXT_AGENT_SRC,
            &serde_json::json!({ "questions": ["q1", "q2"] }),
            &backend,
        )
        .unwrap();

        assert_eq!(
            output["answers"],
            serde_json::json!(["answer one", "answer two"])
        );
        assert_eq!(output["digestLen"], serde_json::json!(64));
        assert_eq!(output["baseDigestStable"], serde_json::json!(true));
        assert_eq!(output["forkDigestsDiffer"], serde_json::json!(true));
        assert_eq!(output["hasTokenEstimate"], serde_json::json!(true));

        // The wire requests: turn 1 sends [doc, q1]; turn 2 extends the same
        // prefix with the assistant turn and q2. The explicit breakpoint marks
        // the doc; auto-marking covers system and the conversation head.
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].messages.len(), 2);
        assert_eq!(requests[1].messages.len(), 4);
        for request in requests.iter() {
            assert!(request
                .system
                .as_deref()
                .unwrap()
                .contains("policy analyst"));
            assert!(request.cache.system.is_some(), "system head must be marked");
            assert!(
                request.messages[0].cache_control.is_some(),
                "explicit doc breakpoint must survive"
            );
            assert!(
                request.messages.last().unwrap().cache_control.is_some(),
                "conversation head must be auto-marked"
            );
        }
        // Turn 2's prefix content is identical to turn 1's request — the
        // property provider caches key on. (The rolling head *marker* moves
        // turn to turn; markers are placement metadata, not content.)
        let content =
            |m: &crate::providers::Message| serde_json::to_string(&(&m.role, &m.content)).unwrap();
        for i in 0..2 {
            assert_eq!(
                content(&requests[1].messages[i]),
                content(&requests[0].messages[i])
            );
        }

        // Durable records: two prompt calls, each carrying the assembled
        // request digest and the observed cache token split.
        let records = ctx.call_log().into_records();
        let prompts: Vec<_> = records.iter().filter(|r| r.function == "prompt").collect();
        assert_eq!(prompts.len(), 2);
        for record in &prompts {
            assert_eq!(record.args["request_digest"].as_str().unwrap().len(), 64);
        }
        let usage_turn1 = prompts[0].token_usage.as_ref().unwrap();
        assert_eq!(usage_turn1.cache_creation_tokens, Some(100));
        assert_eq!(usage_turn1.cache_read_tokens, None);
        let usage_turn2 = prompts[1].token_usage.as_ref().unwrap();
        assert_eq!(usage_turn2.cache_read_tokens, Some(100));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn context_conversation_replays_without_provider_calls() {
        let _env = PROMPT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "chidori-rust-context-replay-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(&path, CONTEXT_AGENT_SRC).unwrap();
        let input = serde_json::json!({ "questions": ["q1", "q2"] });

        // Record a live run.
        let live_ctx = RuntimeContext::new();
        let mut providers = crate::providers::ProviderRegistry::new();
        providers.register(Box::new(SequenceProvider {
            responses: vec!["answer one".to_string(), "answer two".to_string()],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::new(StdMutex::new(Vec::new())),
        }));
        let live_backend = context_test_backend(live_ctx.clone(), providers);
        let live_output = run_agent(&path, CONTEXT_AGENT_SRC, &input, &live_backend).unwrap();
        let records = live_ctx.call_log().into_records();

        // Replay against an EMPTY provider registry: any live LLM call would
        // fail, so identical output proves the conversation came from the log.
        let replay_ctx = RuntimeContext::with_replay(records);
        let replay_backend =
            context_test_backend(replay_ctx, crate::providers::ProviderRegistry::new());
        let replay_output = run_agent(&path, CONTEXT_AGENT_SRC, &input, &replay_backend).unwrap();
        assert_eq!(live_output, replay_output);

        let _ = std::fs::remove_dir_all(dir);
    }

    const CONVERSATION_AGENT_SRC: &str = r#"
        export async function agent(input: { messages: string[] }) {
            const chat = chidori.conversation({
                system: "You are a terse test assistant.",
                model: "test-model",
            });
            const replies: string[] = [];
            for (const message of input.messages) {
                replies.push(await chat.say(message));
            }
            return {
                replies,
                length: chat.length,
                history: chat.history(),
                turnCount: chat.history().length,
            };
        }
    "#;

    #[test]
    fn conversation_helper_threads_turns_and_replays() {
        let _env = PROMPT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "chidori-rust-conversation-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(&path, CONVERSATION_AGENT_SRC).unwrap();
        let input = serde_json::json!({ "messages": ["hi", "again"] });

        // Record a live run: each say() is one durable prompt host call, and the
        // assistant turn threads back into the context for the next message.
        let live_ctx = RuntimeContext::new();
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut providers = crate::providers::ProviderRegistry::new();
        providers.register(Box::new(SequenceProvider {
            responses: vec!["reply one".to_string(), "reply two".to_string()],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::clone(&requests),
        }));
        let live_backend = context_test_backend(live_ctx.clone(), providers);
        let live_output = run_agent(&path, CONVERSATION_AGENT_SRC, &input, &live_backend).unwrap();

        assert_eq!(
            live_output["replies"],
            serde_json::json!(["reply one", "reply two"])
        );
        assert_eq!(live_output["length"], serde_json::json!(2));
        assert_eq!(live_output["turnCount"], serde_json::json!(4));

        // Turn 2 extends turn 1's prefix: [user hi] then [user hi, assistant,
        // user again]. The shared head is what the provider cache keys on.
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].messages.len(), 1);
            assert_eq!(requests[1].messages.len(), 3);
            for request in requests.iter() {
                assert!(request
                    .system
                    .as_deref()
                    .unwrap()
                    .contains("terse test assistant"));
                assert!(request.cache.system.is_some(), "system head must be marked");
            }
        }

        // Replay against an EMPTY provider registry: any live LLM call would
        // fail, so identical output proves the dialogue came from the call log.
        let records = live_ctx.call_log().into_records();
        let replay_ctx = RuntimeContext::with_replay(records);
        let replay_backend =
            context_test_backend(replay_ctx, crate::providers::ProviderRegistry::new());
        let replay_output =
            run_agent(&path, CONVERSATION_AGENT_SRC, &input, &replay_backend).unwrap();
        assert_eq!(live_output, replay_output);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn chat_turn_loop_replays_prior_turns_and_only_calls_provider_for_the_new_message() {
        // Mirrors `chidori chat`: each turn re-runs the conversational agent
        // with the prior call log replayed and one more message appended, so
        // only the newest message reaches the provider.
        let _env = PROMPT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("chidori-rust-chat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(&path, CONVERSATION_AGENT_SRC).unwrap();

        // Turn 1: messages = [hi]. One live provider call.
        let ctx1 = RuntimeContext::new();
        let mut providers1 = crate::providers::ProviderRegistry::new();
        providers1.register(Box::new(SequenceProvider {
            responses: vec!["reply one".to_string()],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::new(StdMutex::new(Vec::new())),
        }));
        let backend1 = context_test_backend(ctx1.clone(), providers1);
        let out1 = run_agent(
            &path,
            CONVERSATION_AGENT_SRC,
            &serde_json::json!({ "messages": ["hi"] }),
            &backend1,
        )
        .unwrap();
        assert_eq!(out1["replies"], serde_json::json!(["reply one"]));
        let call_log = ctx1.call_log().into_records();

        // Turn 2: messages = [hi, again], replaying turn 1's log. The first
        // say() replays "reply one" for free; only the second say() is live, so
        // the provider — which has just ONE response — is called exactly once.
        let calls2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ctx2 = RuntimeContext::with_replay(call_log);
        let mut providers2 = crate::providers::ProviderRegistry::new();
        providers2.register(Box::new(CountingProvider {
            response: "reply two".to_string(),
            calls: Arc::clone(&calls2),
        }));
        let backend2 = context_test_backend(ctx2, providers2);
        let out2 = run_agent(
            &path,
            CONVERSATION_AGENT_SRC,
            &serde_json::json!({ "messages": ["hi", "again"] }),
            &backend2,
        )
        .unwrap();
        assert_eq!(
            out2["replies"],
            serde_json::json!(["reply one", "reply two"])
        );
        assert_eq!(
            calls2.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the new message should reach the provider"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    const COMPACT_AGENT_SRC: &str = r#"
        export async function agent(input: { questions: string[] }) {
            let ctx = chidori.context()
                .system("You are a terse assistant for the compaction test.");
            for (const q of input.questions) {
                ctx = ctx.user(q);
                const r = await ctx.prompt({ model: "test-model" });
                ctx = r.context;
            }
            const beforeTokens = ctx.estimateTokens();
            const underBudget = await ctx.compact({ budgetTokens: 1000000 });
            const compacted = await ctx.compact({ keepTurns: 2 });
            const next = compacted.user("compact-final-question?");
            const r = await next.prompt({ model: "test-model" });
            return {
                finalText: r.text,
                noopUnderBudget: underBudget === ctx,
                compactedIsNew: compacted !== ctx,
                shrank: compacted.estimateTokens() < beforeTokens,
            };
        }
    "#;

    #[test]
    fn context_compact_summarizes_old_turns_into_recorded_segment() {
        let _env = PROMPT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = RuntimeContext::new();
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-compact-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(&path, COMPACT_AGENT_SRC).unwrap();

        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut providers = crate::providers::ProviderRegistry::new();
        providers.register(Box::new(SequenceProvider {
            responses: vec![
                "a long first answer about compaction alpha".to_string(),
                "a long second answer about compaction beta".to_string(),
                "a long third answer about compaction gamma".to_string(),
                "brief summary".to_string(),
                "final answer".to_string(),
            ],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::clone(&requests),
        }));
        let backend = context_test_backend(ctx.clone(), providers);
        let input = serde_json::json!({
            "questions": ["compact-q-alpha?", "compact-q-beta?", "compact-q-gamma?"]
        });
        let output = run_agent(&path, COMPACT_AGENT_SRC, &input, &backend).unwrap();

        assert_eq!(output["finalText"], serde_json::json!("final answer"));
        // Under budget and "nothing old enough" paths are pure no-ops that
        // return the SAME context value without a host call.
        assert_eq!(output["noopUnderBudget"], serde_json::json!(true));
        assert_eq!(output["compactedIsNew"], serde_json::json!(true));
        assert_eq!(output["shrank"], serde_json::json!(true));

        let requests = requests.lock().unwrap();
        // 3 conversation turns + 1 summarization call + 1 post-compact turn;
        // the under-budget compact made NO provider call.
        assert_eq!(requests.len(), 5);

        // The summarization request: transcript of the old turns as one user
        // message under the summarizer system instructions.
        let summarize = &requests[3];
        assert!(summarize
            .system
            .as_deref()
            .unwrap()
            .contains("compact conversation history"));
        assert_eq!(summarize.messages.len(), 1);
        let transcript = match &summarize.messages[0].content[0] {
            crate::providers::ContentBlock::Text { text } => text.clone(),
            other => panic!("expected text transcript, got {other:?}"),
        };
        assert!(transcript.contains("User: compact-q-alpha?"));
        assert!(transcript.contains("Assistant: a long first answer about compaction alpha"));
        assert!(transcript.contains("User: compact-q-beta?"));
        // The kept turns are NOT summarized.
        assert!(!transcript.contains("compact-q-gamma?"));

        // The post-compact request: summary segment + the two kept turns +
        // the new question, with a fresh cache breakpoint on the summary.
        let after = &requests[4];
        assert_eq!(after.messages.len(), 4);
        let summary_text = match &after.messages[0].content[0] {
            crate::providers::ContentBlock::Text { text } => text.clone(),
            other => panic!("expected summary text, got {other:?}"),
        };
        assert!(summary_text.contains("<conversation-summary>"));
        assert!(summary_text.contains("brief summary"));
        assert!(
            after.messages[0].cache_control.is_some(),
            "summary segment must carry a fresh cache breakpoint"
        );
        let kept_q = match &after.messages[1].content[0] {
            crate::providers::ContentBlock::Text { text } => text.clone(),
            other => panic!("expected kept user turn, got {other:?}"),
        };
        assert_eq!(kept_q, "compact-q-gamma?");

        // The summarization is a normal recorded prompt: 5 prompt records.
        let records = ctx.call_log().into_records();
        let prompts: Vec<_> = records.iter().filter(|r| r.function == "prompt").collect();
        assert_eq!(prompts.len(), 5);

        // Replay against an empty provider registry reproduces the whole run,
        // compaction included, from the call log alone.
        let replay_ctx = RuntimeContext::with_replay(records);
        let replay_backend =
            context_test_backend(replay_ctx, crate::providers::ProviderRegistry::new());
        let replay_output = run_agent(&path, COMPACT_AGENT_SRC, &input, &replay_backend).unwrap();
        assert_eq!(output, replay_output);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// Removes the prompt-cache env flag even if the test panics, so a failure
    /// can't leave the process-global cache enabled for unrelated tests.
    struct PromptCacheEnvGuard;
    impl Drop for PromptCacheEnvGuard {
        fn drop(&mut self) {
            std::env::remove_var("CHIDORI_PROMPT_CACHE_DIR");
        }
    }

    #[test]
    fn local_prompt_cache_serves_identical_request_without_provider() {
        let _env = PROMPT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "chidori-rust-prompt-cache-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            export async function agent(input: {}) {
                const text = await chidori.prompt(
                    "local-prompt-cache-unique-question?",
                    { model: "test-model" },
                );
                return { text };
            }
        "#;
        std::fs::write(&path, src).unwrap();
        std::env::set_var(
            "CHIDORI_PROMPT_CACHE_DIR",
            dir.join("prompt-cache").to_str().unwrap(),
        );
        let _cache_env = PromptCacheEnvGuard;

        // First run pays the provider and populates the cache.
        let first_ctx = RuntimeContext::new();
        let first_calls = Arc::new(StdMutex::new(Vec::new()));
        let mut providers = crate::providers::ProviderRegistry::new();
        providers.register(Box::new(SequenceProvider {
            responses: vec!["the locally cached answer".to_string()],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::clone(&first_calls),
        }));
        let first_backend = context_test_backend(first_ctx.clone(), providers);
        let first_output = run_agent(&path, src, &serde_json::json!({}), &first_backend).unwrap();
        assert_eq!(
            first_output,
            serde_json::json!({ "text": "the locally cached answer" })
        );
        assert_eq!(first_calls.lock().unwrap().len(), 1);

        // A FRESH run (empty call log, so no replay) issuing the identical
        // request is served from the local cache: zero provider calls, yet it
        // records an identical result as a normal CallRecord.
        let second_ctx = RuntimeContext::new();
        let second_calls = Arc::new(StdMutex::new(Vec::new()));
        let mut providers = crate::providers::ProviderRegistry::new();
        providers.register(Box::new(SequenceProvider {
            responses: vec!["WRONG: provider must not be consulted".to_string()],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::clone(&second_calls),
        }));
        let second_backend = context_test_backend(second_ctx.clone(), providers);
        let second_output = run_agent(&path, src, &serde_json::json!({}), &second_backend).unwrap();
        assert_eq!(second_output, first_output);
        assert_eq!(second_calls.lock().unwrap().len(), 0);

        let first_records = first_ctx.call_log().into_records();
        let second_records = second_ctx.call_log().into_records();
        let first_prompt = first_records
            .iter()
            .find(|r| r.function == "prompt")
            .unwrap();
        let second_prompt = second_records
            .iter()
            .find(|r| r.function == "prompt")
            .unwrap();
        assert_eq!(second_prompt.result, first_prompt.result);
        assert_eq!(second_prompt.args, first_prompt.args);
        // The first run paid tokens; the cache-served run paid none.
        assert!(first_prompt.token_usage.is_some());
        assert!(second_prompt.token_usage.is_none());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prompt_non_empty_option_rejects_blank_reply_and_defaults_stay_lenient() {
        // Round-4 usability finding: a response truncated to emptiness flows
        // on as "" and the run "succeeds" with an empty product. The opt-in
        // `nonEmpty: true` prompt option must turn that into a catchable
        // error; WITHOUT the option the empty string still resolves (default
        // behavior unchanged). Whitespace-only output counts as empty.
        let _env = PROMPT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = RuntimeContext::new();
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-nonempty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            export async function agent(input: {}) {
                let guarded: string | null = null;
                let error = "";
                try {
                    guarded = await chidori.prompt("guarded-empty-question?", {
                        model: "test-model",
                        nonEmpty: true,
                    });
                } catch (e: any) {
                    error = String(e && e.message ? e.message : e);
                }
                const unguarded = await chidori.prompt("unguarded-empty-question?", {
                    model: "test-model",
                });
                return { guarded, error, unguarded };
            }
        "#;
        std::fs::write(&path, src).unwrap();

        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut providers = crate::providers::ProviderRegistry::new();
        providers.register(Box::new(SequenceProvider {
            // Whitespace-only for the guarded call (trims to empty), truly
            // empty for the unguarded one.
            responses: vec!["   \n".to_string(), String::new()],
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::clone(&requests),
        }));
        let backend = context_test_backend(ctx.clone(), providers);
        let output = run_agent(&path, src, &serde_json::json!({}), &backend).unwrap();

        // The guarded prompt rejected: the assignment never happened and the
        // error names the failure, the likely truncation cause, and the knobs.
        assert_eq!(output["guarded"], serde_json::Value::Null);
        let error = output["error"].as_str().unwrap();
        assert!(
            error.contains("no visible output"),
            "error must name the failure, got: {error}"
        );
        assert!(
            error.contains("truncated") && error.contains("maxTokens"),
            "error must point at the likely cause and remedy, got: {error}"
        );
        // The unguarded prompt kept the default lenient behavior: "".
        assert_eq!(output["unguarded"], serde_json::json!(""));
        // Both calls actually reached the provider (the guard runs on the
        // reply, it does not short-circuit the request).
        assert_eq!(requests.lock().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn run_agent_resolves_relative_module_imports() {
        // A multi-file agent: the entry imports a helper from a sibling `.ts`
        // module. The rust engine resolves + compiles + links the graph.
        let ctx = RuntimeContext::new();
        let dir = std::env::temp_dir().join(format!("chidori-rust-mods-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("lib")).unwrap();

        std::fs::write(
            dir.join("lib").join("math.ts"),
            r#"
            export function triple(x: number): number { return x * 3; }
            export const BONUS = 1;
            "#,
        )
        .unwrap();

        let agent_path = dir.join("agent.ts");
        let agent_src = r#"
            import { chidori } from "chidori:agent";
            import { triple, BONUS } from "./lib/math";
            export async function agent(input: { value: number }) {
                chidori.log("computing");
                return { value: triple(input.value) + BONUS };
            }
        "#;
        std::fs::write(&agent_path, agent_src).unwrap();

        let tools = Arc::new(ToolRegistry::new());
        let backend = test_backend(ctx.clone(), tools);
        let output = run_agent(
            &agent_path,
            agent_src,
            &serde_json::json!({ "value": 10 }),
            &backend,
        )
        .unwrap();
        assert_eq!(output, serde_json::json!({ "value": 31 }));

        let records = ctx.call_log().into_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].function, "log");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dom_is_available_and_render_effect_is_journaled_and_replayed() {
        // P0: the virtual DOM is wired into the durable runtime. An agent builds
        // a tree via `document` and flushes it with `chidori.renderDOM()`, which
        // records a durable `dom_render` effect. On replay the effect is served
        // from the journal and the run reproduces identically.
        let dir = std::env::temp_dir().join(format!("chidori-dom-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            export async function agent(input: { name: string }, chidori) {
                const el = document.createElement('div');
                el.id = 'root';
                el.textContent = 'hello ' + input.name;
                document.body.appendChild(el);
                const batch = chidori.renderDOM();
                return {
                    html: document.body.innerHTML,
                    count: batch.mutations.length,
                    version: batch.version,
                };
            }
        "#;
        std::fs::write(&path, src).unwrap();

        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx.clone(), Arc::new(ToolRegistry::new()));
        let out = run_agent(
            &path,
            src,
            &serde_json::json!({ "name": "world" }),
            &backend,
        )
        .unwrap();

        assert!(
            out["html"]
                .as_str()
                .unwrap()
                .contains("<div id=\"root\">hello world</div>"),
            "document built in the real runtime: {out:?}"
        );
        assert!(out["count"].as_u64().unwrap() > 0);
        assert_eq!(out["version"].as_u64().unwrap(), 1);

        let records = ctx.call_log().into_records();
        assert!(
            records.iter().any(|r| r.function == "dom_render"),
            "dom_render was not journaled: {:?}",
            records.iter().map(|r| &r.function).collect::<Vec<_>>()
        );

        // Replay: the recorded journal serves `dom_render`; the run reproduces.
        let ctx2 = RuntimeContext::with_replay(records);
        let backend2 = test_backend(ctx2.clone(), Arc::new(ToolRegistry::new()));
        let out2 = run_agent(
            &path,
            src,
            &serde_json::json!({ "name": "world" }),
            &backend2,
        )
        .unwrap();
        assert_eq!(out2, out, "replay diverged from the recorded run");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn agent_imports_react_and_renders_jsx() {
        // P1: `import React from 'react'` resolves to the vendored bundle, JSX in
        // a `.tsx` agent lowers to React.createElement, and react-dom/server
        // renders it — all through the real runtime, no node_modules install.
        let dir = std::env::temp_dir().join(format!("chidori-react-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.tsx");
        let src = r#"
            import React from "react";
            import { renderToStaticMarkup } from "react-dom/server";

            function Card(props: { title: string; items: string[] }) {
                return (
                    <div className="card">
                        <h2>{props.title}</h2>
                        <ul>{props.items.map((t) => <li>{t}</li>)}</ul>
                        <button>Subscribe</button>
                    </div>
                );
            }

            export async function agent(input: { title: string }) {
                const html = renderToStaticMarkup(
                    React.createElement(Card, { title: input.title, items: ["A", "B"] }),
                );
                return { html };
            }
        "#;
        std::fs::write(&path, src).unwrap();

        let ctx = RuntimeContext::new();
        let backend = test_backend(ctx, Arc::new(ToolRegistry::new()));
        let out = run_agent(&path, src, &serde_json::json!({ "title": "Pro" }), &backend).unwrap();
        let html = out["html"].as_str().unwrap();
        assert!(html.contains("<div class=\"card\">"), "got: {html}");
        assert!(html.contains("<h2>Pro</h2>"), "got: {html}");
        assert!(html.contains("<li>A</li><li>B</li>"), "got: {html}");
        assert!(html.contains("<button>Subscribe</button>"), "got: {html}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn execution_limits_parse_the_op_budget_and_overrides_scope_to_the_thread() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            ExecutionLimits::from_lookup(env(&[])).op_budget,
            Some(5_000_000_000)
        );
        assert_eq!(
            ExecutionLimits::from_lookup(env(&[("CHIDORI_JS_OP_BUDGET", " 42 ")])).op_budget,
            Some(42)
        );
        assert_eq!(
            ExecutionLimits::from_lookup(env(&[("CHIDORI_JS_OP_BUDGET", "0")])).op_budget,
            None
        );

        let outer = OpBudgetOverride::set(Some(7));
        assert_eq!(ExecutionLimits::from_env().op_budget, Some(7));
        {
            let _inner = OpBudgetOverride::set(None);
            assert_eq!(ExecutionLimits::from_env().op_budget, None);
            // Another thread never sees this thread's override.
            std::thread::spawn(|| {
                assert_eq!(OP_BUDGET_OVERRIDE.with(std::cell::Cell::get), None);
            })
            .join()
            .unwrap();
        }
        assert_eq!(ExecutionLimits::from_env().op_budget, Some(7));
        drop(outer);
        assert_eq!(OP_BUDGET_OVERRIDE.with(std::cell::Cell::get), None);
    }

    #[test]
    fn run_agent_opcode_budget_terminates_infinite_loop() {
        // The opcode budget wired into `run_module` must bound pure-JS compute so
        // a runaway loop terminates with an error instead of hanging the host. We
        // force a modest budget on this thread only (never via the
        // process-global env var, which concurrent tests would observe) and
        // run an infinite loop.
        let budget = OpBudgetOverride::set(Some(5_000_000));
        let ctx = RuntimeContext::new();
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-budget-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        let src = r#"
            export async function agent() {
                let n = 0;
                while (true) { n = n + 1; }
                return { n };
            }
        "#;
        std::fs::write(&path, src).unwrap();

        let tools = Arc::new(ToolRegistry::new());
        let backend = test_backend(ctx, tools);
        let result = run_agent(&path, src, &serde_json::json!({}), &backend);
        drop(budget);

        let err = result.expect_err("infinite loop should exhaust the opcode budget");
        let msg = err.to_string();
        assert!(
            msg.contains("budget") || msg.contains("RangeError"),
            "expected an opcode-budget error, got: {msg}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rust_engine_round_trips_through_the_trait_seam() {
        // A durable program that blocks on a host effect, is snapshotted, then
        // restored and resumed via the SnapshotCapableJsEngine trait.
        let bundle = r#"
            async function main() {
                const a = await fetchValue('a');
                const b = await fetchValue('b');
                report(a + b);
            }
            main();
        "#;
        let mut eng = RustReplayEngine::start(bundle, &["fetchValue", "report"]);

        // Run to the first host block.
        let state = eng.run_jobs_until_blocked().unwrap();
        let id = match state {
            JsRunState::BlockedOnHostOperation(id) => id,
            JsRunState::Completed => panic!("expected to block on fetchValue"),
        };
        let (name, _args) = eng.pending_op(id).unwrap();
        assert_eq!(name, "fetchValue");

        // Resolve it and snapshot mid-flight.
        eng.resolve_host_promise(id, serde_json::json!(10)).unwrap();
        let blob = eng.snapshot().unwrap();

        // Restore in a fresh engine (re-evaluates bundle, replays the journal).
        let mut eng2 = RustReplayEngine::restore(&blob).unwrap();
        let state2 = eng2.run_jobs_until_blocked().unwrap();
        let id2 = match state2 {
            JsRunState::BlockedOnHostOperation(id) => id,
            JsRunState::Completed => panic!("expected to block on the second fetchValue"),
        };
        eng2.resolve_host_promise(id2, serde_json::json!(32))
            .unwrap();
        // The report effect now blocks; resolve it and finish.
        if let JsRunState::BlockedOnHostOperation(id3) = eng2.run_jobs_until_blocked().unwrap() {
            let (n, args) = eng2.pending_op(id3).unwrap();
            assert_eq!(n, "report");
            assert_eq!(args[0], serde_json::json!(42));
            eng2.resolve_host_promise(id3, serde_json::json!(null))
                .unwrap();
        } else {
            panic!("expected report effect");
        }
        assert!(matches!(
            eng2.run_jobs_until_blocked().unwrap(),
            JsRunState::Completed
        ));
    }

    /// Run a pure-compute agent (no host effects) through the full engine path
    /// (direct TypeScript compile + module graph + `node:` shims) and return its completed value.
    fn run_compute_agent(name: &str, source: &str) -> serde_json::Value {
        let ctx = RuntimeContext::new();
        let dir =
            std::env::temp_dir().join(format!("chidori-rust-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.ts");
        std::fs::write(&path, source).unwrap();
        let tools = Arc::new(ToolRegistry::new());
        let backend = test_backend(ctx, tools);
        let output = run_agent(&path, source, &serde_json::json!({}), &backend)
            .unwrap_or_else(|e| panic!("{name} agent errored: {e:?}"));
        let _ = std::fs::remove_dir_all(dir);
        output
    }

    #[test]
    fn run_agent_node_path_posix_surface() {
        // Covers the default + named import forms and the `path.posix`
        // self-alias. (Bare builtin specifiers — `import path from "path"` —
        // resolve to the same shim; see run_agent_bare_builtin_specifiers.)
        let out = run_compute_agent(
            "node-path",
            r#"
            import path from "node:path";
            import { join, basename } from "node:path";
            export async function agent() {
                return {
                    join: path.join("/a", "b", "..", "c.txt"),
                    resolve: path.resolve("/a/b", "../c"),
                    dirname: path.dirname("/a/b/c.txt"),
                    basename: basename("/a/b/c.txt", ".txt"),
                    extname: path.extname("index.test.ts"),
                    normalize: path.normalize("/a/./b/../c/"),
                    isAbsolute: path.isAbsolute("/x"),
                    notAbsolute: path.isAbsolute("x/y"),
                    relative: path.relative("/a/b/c", "/a/b/d/e"),
                    parsed: path.parse("/a/b/c.txt"),
                    format: path.format({ dir: "/a/b", name: "c", ext: ".txt" }),
                    sep: path.sep,
                    delimiter: path.delimiter,
                    posixIsSelf: path.posix === path.posix.posix,
                    namedJoin: join("a", "b"),
                };
            }
            "#,
        );
        assert_eq!(out["join"], serde_json::json!("/a/c.txt"));
        assert_eq!(out["resolve"], serde_json::json!("/a/c"));
        assert_eq!(out["dirname"], serde_json::json!("/a/b"));
        assert_eq!(out["basename"], serde_json::json!("c"));
        assert_eq!(out["extname"], serde_json::json!(".ts"));
        assert_eq!(out["normalize"], serde_json::json!("/a/c/"));
        assert_eq!(out["isAbsolute"], serde_json::json!(true));
        assert_eq!(out["notAbsolute"], serde_json::json!(false));
        assert_eq!(out["relative"], serde_json::json!("../d/e"));
        assert_eq!(out["parsed"]["base"], serde_json::json!("c.txt"));
        assert_eq!(out["parsed"]["ext"], serde_json::json!(".txt"));
        assert_eq!(out["parsed"]["name"], serde_json::json!("c"));
        assert_eq!(out["parsed"]["dir"], serde_json::json!("/a/b"));
        assert_eq!(out["format"], serde_json::json!("/a/b/c.txt"));
        assert_eq!(out["sep"], serde_json::json!("/"));
        assert_eq!(out["delimiter"], serde_json::json!(":"));
        assert_eq!(out["posixIsSelf"], serde_json::json!(true));
        assert_eq!(out["namedJoin"], serde_json::json!("a/b"));
    }

    #[test]
    fn run_agent_node_path_posix_subpath_reexports() {
        // The `node:path/posix` subpath shim must re-export node:path's surface.
        let out = run_compute_agent(
            "node-path-posix",
            r#"
            import posix, { join } from "node:path/posix";
            export async function agent() {
                return { default: posix.join("/a", "b"), named: join("x", "y") };
            }
            "#,
        );
        assert_eq!(out["default"], serde_json::json!("/a/b"));
        assert_eq!(out["named"], serde_json::json!("x/y"));
    }

    #[test]
    fn run_agent_node_path_win32_table_is_real() {
        // `path.win32` is a real win32 implementation, not an alias of posix:
        // backslash separator, `;` delimiter, drive letters, drive-relative
        // paths and UNC roots. The module default stays posix (the chidori VFS
        // is posix), and `node:path/win32` serves the same object.
        let out = run_compute_agent(
            "node-path-win32",
            r#"
            import path from "node:path";
            import win32, { join as win32Join } from "node:path/win32";
            export async function agent() {
                return {
                    sep: path.win32.sep,
                    delimiter: path.win32.delimiter,
                    defaultSep: path.sep,
                    join: path.win32.join("C:\\foo", "..", "bar\\baz.txt"),
                    unc: path.win32.join("//server", "share"),
                    driveRelative: path.win32.normalize("C:..\\abc"),
                    resolve: path.win32.resolve("c:/blah\\blah", "d:/games", "c:../a"),
                    isAbsolute: path.win32.isAbsolute("C:\\x"),
                    driveNotAbsolute: path.win32.isAbsolute("C:x"),
                    parsedRoot: path.win32.parse("\\\\server\\share\\file").root,
                    namespaced: path.win32.toNamespacedPath("C:\\foo"),
                    relative: path.win32.relative("c:/AaAa/bbbb", "c:/aaaa/cccc"),
                    posixUntouched: path.join("/a", "b\\c"),
                    subpathSame: win32 === path.win32,
                    subpathJoin: win32Join("C:\\a", "b"),
                    selfAlias: path.win32.win32 === path.win32,
                    crossAlias: path.win32.posix === path.posix,
                };
            }
            "#,
        );
        assert_eq!(out["sep"], serde_json::json!("\\"));
        assert_eq!(out["delimiter"], serde_json::json!(";"));
        assert_eq!(out["defaultSep"], serde_json::json!("/"));
        assert_eq!(out["join"], serde_json::json!("C:\\bar\\baz.txt"));
        assert_eq!(out["unc"], serde_json::json!("\\\\server\\share\\"));
        assert_eq!(out["driveRelative"], serde_json::json!("C:..\\abc"));
        assert_eq!(out["resolve"], serde_json::json!("c:\\blah\\a"));
        assert_eq!(out["isAbsolute"], serde_json::json!(true));
        assert_eq!(out["driveNotAbsolute"], serde_json::json!(false));
        assert_eq!(out["parsedRoot"], serde_json::json!("\\\\server\\share\\"));
        assert_eq!(out["namespaced"], serde_json::json!("\\\\?\\C:\\foo"));
        assert_eq!(out["relative"], serde_json::json!("..\\cccc"));
        // The posix table keeps treating a backslash as an ordinary character.
        assert_eq!(out["posixUntouched"], serde_json::json!("/a/b\\c"));
        assert_eq!(out["subpathSame"], serde_json::json!(true));
        assert_eq!(out["subpathJoin"], serde_json::json!("C:\\a\\b"));
        assert_eq!(out["selfAlias"], serde_json::json!(true));
        assert_eq!(out["crossAlias"], serde_json::json!(true));
    }

    #[test]
    fn run_agent_node_events_emitter_surface() {
        let out = run_compute_agent(
            "node-events",
            r#"
            import EventEmitter, { once } from "node:events";
            export async function agent() {
                const ee = new EventEmitter();
                const seen = [];
                const onData = (x) => seen.push("on:" + x);
                ee.on("data", onData);
                ee.once("data", (x) => seen.push("once:" + x));
                ee.emit("data", 1);
                ee.emit("data", 2);
                const countBefore = ee.listenerCount("data");
                ee.off("data", onData);
                const countAfter = ee.listenerCount("data");
                ee.on("other", () => {});
                const names = ee.eventNames();
                const p = once(ee, "ready");
                ee.emit("ready", "go");
                const readyArgs = await p;
                return { seen, countBefore, countAfter, names, readyArgs };
            }
            "#,
        );
        assert_eq!(out["seen"], serde_json::json!(["on:1", "once:1", "on:2"]));
        assert_eq!(out["countBefore"], serde_json::json!(1));
        assert_eq!(out["countAfter"], serde_json::json!(0));
        assert_eq!(out["names"], serde_json::json!(["other"]));
        assert_eq!(out["readyArgs"], serde_json::json!(["go"]));
    }

    #[test]
    fn run_agent_bare_builtin_specifiers() {
        // Node resolves unprefixed builtin names (`path`, `events`) to core
        // modules ahead of node_modules; the chidori resolver mirrors that,
        // serving the same shim (same module instance) as the node: form.
        let out = run_compute_agent(
            "bare-builtins",
            r#"
            import path from "path";
            import prefixed from "node:path";
            import { EventEmitter } from "events";
            import { StringDecoder } from "string_decoder";
            export async function agent() {
                const ee = new EventEmitter();
                let got = null;
                ee.on("x", (v) => { got = v; });
                ee.emit("x", 7);
                return {
                    joined: path.join("a", "b"),
                    sameModule: path === prefixed,
                    got,
                    decoded: new StringDecoder("utf8").write(new TextEncoder().encode("hi")),
                };
            }
            "#,
        );
        assert_eq!(out["joined"], serde_json::json!("a/b"));
        assert_eq!(out["sameModule"], serde_json::json!(true));
        assert_eq!(out["got"], serde_json::json!(7));
        assert_eq!(out["decoded"], serde_json::json!("hi"));
    }

    #[test]
    fn run_agent_node_querystring_and_string_decoder() {
        let out = run_compute_agent(
            "node-querystring",
            r#"
            import qs from "node:querystring";
            import { StringDecoder } from "node:string_decoder";
            export async function agent() {
                const parsed = qs.parse("a=1&b=two&b=three&c");
                const roundtrip = qs.stringify({ x: "hello world", tags: ["p", "q"] });
                // Multi-byte char split across writes must not corrupt: é is
                // 0xC3 0xA9 in UTF-8.
                const dec = new StringDecoder("utf8");
                const part1 = dec.write(new Uint8Array([0x63, 0x61, 0x66, 0xc3]));
                const part2 = dec.write(new Uint8Array([0xa9]));
                const tail = dec.end();
                return {
                    a: parsed.a, b: parsed.b, c: parsed.c,
                    roundtrip,
                    split: part1 + part2 + tail,
                };
            }
            "#,
        );
        assert_eq!(out["a"], serde_json::json!("1"));
        assert_eq!(out["b"], serde_json::json!(["two", "three"]));
        assert_eq!(out["c"], serde_json::json!(""));
        assert_eq!(
            out["roundtrip"],
            serde_json::json!("x=hello%20world&tags=p&tags=q")
        );
        assert_eq!(out["split"], serde_json::json!("café"));
    }

    #[test]
    fn run_agent_node_punycode_surface() {
        let out = run_compute_agent(
            "node-punycode",
            r#"
            import punycode from "node:punycode";
            export async function agent() {
                return {
                    ascii: punycode.toASCII("mañana.com"),
                    unicode: punycode.toUnicode("xn--maana-pta.com"),
                    encoded: punycode.encode("münchen"),
                    decoded: punycode.decode("mnchen-3ya"),
                };
            }
            "#,
        );
        assert_eq!(out["ascii"], serde_json::json!("xn--maana-pta.com"));
        assert_eq!(out["unicode"], serde_json::json!("mañana.com"));
        assert_eq!(out["encoded"], serde_json::json!("mnchen-3ya"));
        assert_eq!(out["decoded"], serde_json::json!("münchen"));
    }

    #[test]
    fn run_agent_node_stream_pipeline_and_iteration() {
        let out = run_compute_agent(
            "node-stream",
            r#"
            import { Readable, Writable, Transform, PassThrough } from "node:stream";
            import { pipeline } from "node:stream/promises";
            import { text } from "node:stream/consumers";
            export async function agent() {
                // pipeline: source -> transform -> sink.
                const upper = new Transform({
                    transform(chunk, encoding, callback) {
                        callback(null, String(chunk).toUpperCase());
                    },
                });
                const collected = [];
                const sink = new Writable({
                    write(chunk, encoding, callback) {
                        collected.push(String(chunk));
                        callback(null);
                    },
                });
                await pipeline(Readable.from(["ab", "cd"]), upper, sink);

                // Async iteration over a Readable.
                const iterated = [];
                for await (const chunk of Readable.from([1, 2, 3])) iterated.push(chunk);

                // Consumers over a PassThrough fed by write/end.
                const pass = new PassThrough();
                const textPromise = text(pass);
                pass.write("hello ");
                pass.end("world");

                // Event order: finish fires after end() completes writes.
                const events = [];
                const w = new Writable({
                    write(chunk, encoding, callback) { events.push("w:" + chunk); callback(null); },
                    final(callback) { events.push("final"); callback(null); },
                });
                w.on("finish", () => events.push("finish"));
                w.write("x");
                w.end();
                await new Promise((resolve) => w.on("close", resolve));

                return {
                    collected,
                    iterated,
                    text: await textPromise,
                    events,
                };
            }
            "#,
        );
        assert_eq!(out["collected"], serde_json::json!(["AB", "CD"]));
        assert_eq!(out["iterated"], serde_json::json!([1, 2, 3]));
        assert_eq!(out["text"], serde_json::json!("hello world"));
        assert_eq!(out["events"], serde_json::json!(["w:x", "final", "finish"]));
    }

    #[test]
    fn run_agent_node_timers_promises_virtual_clock() {
        let out = run_compute_agent(
            "node-timers",
            r#"
            import { setTimeout as sleep, scheduler } from "node:timers/promises";
            import timers from "node:timers";
            export async function agent() {
                const before = globalThis.__chidori_now;
                await sleep(250, undefined);
                const after = globalThis.__chidori_now;
                await scheduler.wait(50);
                const value = await sleep(10, "done");
                // node:timers handles support unref() and clear by handle.
                let fired = false;
                const handle = timers.setTimeout(() => { fired = true; }, 5);
                handle.unref();
                timers.clearTimeout(handle);
                await sleep(20, undefined);
                return { advanced: after - before, value, fired };
            }
            "#,
        );
        assert_eq!(out["advanced"], serde_json::json!(250));
        assert_eq!(out["value"], serde_json::json!("done"));
        assert_eq!(out["fired"], serde_json::json!(false));
    }

    #[test]
    fn run_agent_node_async_hooks_and_diagnostics() {
        let out = run_compute_agent(
            "node-async-hooks",
            r#"
            import { AsyncLocalStorage, AsyncResource } from "node:async_hooks";
            import dc from "node:diagnostics_channel";
            export async function agent() {
                const als = new AsyncLocalStorage();
                const inside = als.run({ user: "ada" }, () => {
                    const store = als.getStore();
                    return store ? store.user : null;
                });
                const outside = als.getStore() === undefined;
                const resource = new AsyncResource("test");
                const bound = resource.bind(function () { return "bound"; });

                const seen = [];
                const ch = dc.channel("app:events");
                const onMessage = (message, name) => seen.push(name + ":" + message.n);
                dc.subscribe("app:events", onMessage);
                ch.publish({ n: 1 });
                const hadSubs = ch.hasSubscribers;
                dc.unsubscribe("app:events", onMessage);
                ch.publish({ n: 2 });
                return { inside, outside, bound: bound(), seen, hadSubs };
            }
            "#,
        );
        assert_eq!(out["inside"], serde_json::json!("ada"));
        assert_eq!(out["outside"], serde_json::json!(true));
        assert_eq!(out["bound"], serde_json::json!("bound"));
        assert_eq!(out["seen"], serde_json::json!(["app:events:1"]));
        assert_eq!(out["hadSubs"], serde_json::json!(true));
    }

    #[test]
    fn run_agent_node_module_net_util_surface() {
        let out = run_compute_agent(
            "node-module-net",
            r#"
            import { builtinModules, isBuiltin } from "node:module";
            import net from "node:net";
            import util, { format } from "node:util";
            import { isDate } from "node:util/types";
            import os from "node:os";
            import process from "node:process";
            export async function agent() {
                return {
                    hasStream: builtinModules.indexOf("stream") !== -1,
                    isBuiltinPrefixed: isBuiltin("node:zlib"),
                    isBuiltinBare: isBuiltin("querystring"),
                    notBuiltin: isBuiltin("lodash"),
                    ip4: net.isIP("127.0.0.1"),
                    ip6: net.isIP("::ffff:10.0.0.1"),
                    ipNone: net.isIP("999.1.1.1"),
                    formatted: format("%s has %d items (%j)", "cart", 3, { ok: true }),
                    dateCheck: isDate(new Date(0)),
                    typesWired: util.types.isPromise(Promise.resolve()),
                    platform: process.platform,
                    tick: await new Promise((resolve) => process.nextTick(resolve, "ticked")),
                    osPlatform: os.platform(),
                };
            }
            "#,
        );
        assert_eq!(out["hasStream"], serde_json::json!(true));
        assert_eq!(out["isBuiltinPrefixed"], serde_json::json!(true));
        assert_eq!(out["isBuiltinBare"], serde_json::json!(true));
        assert_eq!(out["notBuiltin"], serde_json::json!(false));
        assert_eq!(out["ip4"], serde_json::json!(4));
        assert_eq!(out["ip6"], serde_json::json!(6));
        assert_eq!(out["ipNone"], serde_json::json!(0));
        assert_eq!(
            out["formatted"],
            serde_json::json!("cart has 3 items ({\"ok\":true})")
        );
        assert_eq!(out["dateCheck"], serde_json::json!(true));
        assert_eq!(out["typesWired"], serde_json::json!(true));
        assert_eq!(out["platform"], serde_json::json!("chidori"));
        assert_eq!(out["tick"], serde_json::json!("ticked"));
        assert_eq!(out["osPlatform"], serde_json::json!("chidori"));
    }

    #[test]
    fn run_agent_unsupported_builtins_link_but_fail_loud() {
        // The capability stubs must import cleanly (packages import these at
        // module scope) and throw a clear error only at first use.
        let out = run_compute_agent(
            "node-stubs",
            r#"
            import { spawn } from "node:child_process";
            import dgram from "node:dgram";
            import { Worker, MessageChannel } from "node:worker_threads";
            import cluster from "node:cluster";
            import { lookup } from "node:dns";
            export async function agent() {
                const errors = {};
                try { spawn("ls"); } catch (e) { errors.spawn = e.message; }
                try { dgram.createSocket("udp4"); } catch (e) { errors.dgram = e.message; }
                try { new Worker("./w.js"); } catch (e) { errors.worker = e.message; }
                const dnsError = await new Promise((resolve) => {
                    lookup("example.com", (err) => resolve(err ? err.code : null));
                });
                // MessageChannel is real plumbing, not a stub.
                const { port1, port2 } = new MessageChannel();
                const delivered = new Promise((resolve) => port2.on("message", resolve));
                port1.postMessage({ hello: true });
                return {
                    spawn: errors.spawn,
                    dgram: errors.dgram,
                    worker: errors.worker,
                    dnsError,
                    isPrimary: cluster.isPrimary,
                    message: await delivered,
                };
            }
            "#,
        );
        let spawn_msg = out["spawn"].as_str().unwrap();
        assert!(
            spawn_msg.contains("not supported in the Chidori runtime"),
            "{spawn_msg}"
        );
        let dgram_msg = out["dgram"].as_str().unwrap();
        assert!(
            dgram_msg.contains("not supported in the Chidori runtime"),
            "{dgram_msg}"
        );
        let worker_msg = out["worker"].as_str().unwrap();
        assert!(worker_msg.contains("single-threaded"), "{worker_msg}");
        assert_eq!(out["dnsError"], serde_json::json!("ENOTSUP"));
        assert_eq!(out["isPrimary"], serde_json::json!(true));
        assert_eq!(out["message"], serde_json::json!({ "hello": true }));
    }

    #[test]
    fn run_agent_node_vm_same_realm_contexts() {
        // node:vm is a *functional* same-realm shim: contextified code runs
        // through the engine's own `eval`, in the one existing realm, under the
        // same determinism prelude and capability policy as the agent body. The
        // load-bearing behaviours are (a) the sandbox object is the scope —
        // reads see its properties, and writes (including bare assignments and
        // `var`/function declarations, which are not `with`-bindable) land back
        // on it rather than leaking to the realm global — and (b) a `Script`
        // compiles once and can be re-run against several contexts.
        let out = run_compute_agent(
            "node-vm",
            r#"
            import vm from "node:vm";
            export async function agent() {
                const sandbox = { seed: 2 };
                const ctx = vm.createContext(sandbox);

                // Bare assignment + `var` + function declaration all land on
                // the sandbox, and reads see what the sandbox already holds.
                vm.runInContext("x = [1, 2, 3]; var doubled = seed * 2; function tag() { return 'ok'; }", ctx);

                // A fresh sandbox object is contextified in place.
                const fresh = { checkString: "test" };
                const boxed = vm.runInNewContext("new String(checkString)", fresh);

                // One compiled Script, two contexts, plus this-context eval.
                const script = new vm.Script("seed + 1");
                const other = vm.createContext({ seed: 40 });

                return {
                    x: sandbox.x,
                    doubled: sandbox.doubled,
                    tagged: sandbox.tag(),
                    isContext: vm.isContext(ctx),
                    isNotContext: vm.isContext({}),
                    createdContext: vm.isContext(fresh),
                    boxed: String(boxed),
                    scriptA: script.runInContext(ctx),
                    scriptB: script.runInContext(other),
                    scriptFresh: script.runInNewContext({ seed: 100 }),
                    thisContext: vm.runInThisContext("1 + 1"),
                    compiled: vm.compileFunction("return a + b;", ["a", "b"])(3, 4),
                    // Nothing leaked to the realm global.
                    leakedX: typeof globalThis.x,
                    leakedDoubled: typeof globalThis.doubled,
                    leakedTag: typeof globalThis.tag,
                    // Contexts share the realm's intrinsics — the one honest
                    // divergence from Node, where this would be false.
                    sameRealmIntrinsics: vm.runInNewContext("[]") instanceof Array,
                };
            }
            "#,
        );
        assert_eq!(out["x"], serde_json::json!([1, 2, 3]));
        assert_eq!(out["doubled"], serde_json::json!(4));
        assert_eq!(out["tagged"], serde_json::json!("ok"));
        assert_eq!(out["isContext"], serde_json::json!(true));
        assert_eq!(out["isNotContext"], serde_json::json!(false));
        assert_eq!(out["createdContext"], serde_json::json!(true));
        assert_eq!(out["boxed"], serde_json::json!("test"));
        assert_eq!(out["scriptA"], serde_json::json!(3));
        assert_eq!(out["scriptB"], serde_json::json!(41));
        assert_eq!(out["scriptFresh"], serde_json::json!(101));
        assert_eq!(out["thisContext"], serde_json::json!(2));
        assert_eq!(out["compiled"], serde_json::json!(7));
        assert_eq!(out["leakedX"], serde_json::json!("undefined"));
        assert_eq!(out["leakedDoubled"], serde_json::json!("undefined"));
        assert_eq!(out["leakedTag"], serde_json::json!("undefined"));
        assert_eq!(out["sameRealmIntrinsics"], serde_json::json!(true));
    }

    #[test]
    fn run_agent_node_zlib_round_trips() {
        let out = run_compute_agent(
            "node-zlib",
            r#"
            import zlib from "node:zlib";
            import { pipeline } from "node:stream/promises";
            import { Readable, Writable } from "node:stream";
            import { Buffer } from "node:buffer";
            export async function agent() {
                const input = "the quick brown fox jumps over the lazy dog ".repeat(20);

                // Sync round trips across the codec families.
                const gz = zlib.gzipSync(input);
                const roundGzip = zlib.gunzipSync(gz).toString("utf8");
                const fl = zlib.deflateSync(input, { level: 9 });
                const roundDeflate = zlib.inflateSync(fl).toString("utf8");
                const raw = zlib.deflateRawSync(input);
                const roundRaw = zlib.inflateRawSync(raw).toString("utf8");
                // unzip auto-detects gzip vs zlib framing.
                const roundUnzip = zlib.unzipSync(gz).toString("utf8");

                // Callback form.
                const asyncRound = await new Promise((resolve, reject) => {
                    zlib.gzip(input, (err, compressed) => {
                        if (err) return reject(err);
                        zlib.gunzip(compressed, (err2, restored) => {
                            if (err2) return reject(err2);
                            resolve(restored.toString("utf8"));
                        });
                    });
                });

                // Streaming form: compress then decompress through pipelines.
                const compressedChunks = [];
                await pipeline(
                    Readable.from([input.slice(0, 100), input.slice(100)]),
                    zlib.createGzip(),
                    new Writable({
                        write(chunk, encoding, callback) { compressedChunks.push(chunk); callback(null); },
                    })
                );
                const restoredChunks = [];
                await pipeline(
                    Readable.from(compressedChunks),
                    zlib.createGunzip(),
                    new Writable({
                        write(chunk, encoding, callback) { restoredChunks.push(chunk); callback(null); },
                    })
                );
                let streamed = "";
                for (const c of restoredChunks) streamed += Buffer.from(c).toString("utf8");

                // Brotli family: sync round trip, Node's params-keyed quality
                // option, and the callback form.
                const br = zlib.brotliCompressSync(input);
                const roundBrotli = zlib.brotliDecompressSync(br).toString("utf8");
                const brFast = zlib.brotliCompressSync(input, {
                    params: { [zlib.constants.BROTLI_PARAM_QUALITY]: 1 },
                });
                const roundBrotliFast = zlib.brotliDecompressSync(brFast).toString("utf8");
                const asyncBrotli = await new Promise((resolve, reject) => {
                    zlib.brotliCompress(input, (err, compressed) => {
                        if (err) return reject(err);
                        zlib.brotliDecompress(compressed, (err2, restored) => {
                            if (err2) return reject(err2);
                            resolve(restored.toString("utf8"));
                        });
                    });
                });

                // Corrupt input errors cleanly; determinism holds.
                let corruptError = null;
                try { zlib.gunzipSync("definitely not gzip"); } catch (e) { corruptError = e.message; }
                const deterministic = zlib.gzipSync(input).toString("hex") === gz.toString("hex");

                return {
                    smaller: gz.length < input.length,
                    roundGzip: roundGzip === input,
                    roundDeflate: roundDeflate === input,
                    roundRaw: roundRaw === input,
                    roundUnzip: roundUnzip === input,
                    asyncRound: asyncRound === input,
                    streamed: streamed === input,
                    brotliSmaller: br.length < input.length,
                    roundBrotli: roundBrotli === input,
                    roundBrotliFast: roundBrotliFast === input,
                    asyncBrotli: asyncBrotli === input,
                    corruptError,
                    deterministic,
                    hasConstants: zlib.constants.Z_BEST_COMPRESSION,
                    brotliDefaultQuality: zlib.constants.BROTLI_DEFAULT_QUALITY,
                };
            }
            "#,
        );
        assert_eq!(out["smaller"], serde_json::json!(true));
        assert_eq!(out["roundGzip"], serde_json::json!(true));
        assert_eq!(out["roundDeflate"], serde_json::json!(true));
        assert_eq!(out["roundRaw"], serde_json::json!(true));
        assert_eq!(out["roundUnzip"], serde_json::json!(true));
        assert_eq!(out["asyncRound"], serde_json::json!(true));
        assert_eq!(out["streamed"], serde_json::json!(true));
        assert_eq!(out["brotliSmaller"], serde_json::json!(true));
        assert_eq!(out["roundBrotli"], serde_json::json!(true));
        assert_eq!(out["roundBrotliFast"], serde_json::json!(true));
        assert_eq!(out["asyncBrotli"], serde_json::json!(true));
        assert!(
            out["corruptError"].as_str().unwrap().contains("gunzip"),
            "{:?}",
            out["corruptError"]
        );
        assert_eq!(out["deterministic"], serde_json::json!(true));
        assert_eq!(out["hasConstants"], serde_json::json!(9));
        assert_eq!(out["brotliDefaultQuality"], serde_json::json!(11));
    }

    #[test]
    fn run_agent_fetch_routes_through_captured_http() {
        use std::io::{Read, Write};

        // A one-shot local HTTP server so the request goes through the real
        // captured networking host op (`__chidori_http`) end to end. Loopback
        // must be trusted explicitly — the SSRF guard blocks it by default.
        crate::runtime::ssrf::trust_host("127.0.0.1");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap();
            let body = r#"{"ok":true,"n":7}"#;
            let response = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });

        let source = format!(
            r#"
            export async function agent() {{
                const res = await fetch("http://{addr}/data", {{
                    method: "POST",
                    headers: {{ "x-test": "1" }},
                    body: JSON.stringify({{ hello: "world" }}),
                }});
                const json = await res.json();
                return {{
                    status: res.status,
                    ok: res.ok,
                    contentType: res.headers.get("content-type"),
                    n: json.n,
                    isResponse: res instanceof Response,
                    hasFetch: typeof fetch === "function",
                }};
            }}
            "#
        );
        let out = run_compute_agent("fetch-capture", &source);
        server.join().unwrap();
        assert_eq!(out["status"], serde_json::json!(201));
        assert_eq!(out["ok"], serde_json::json!(true));
        assert_eq!(out["contentType"], serde_json::json!("application/json"));
        assert_eq!(out["n"], serde_json::json!(7));
        assert_eq!(out["isResponse"], serde_json::json!(true));
        assert_eq!(out["hasFetch"], serde_json::json!(true));
    }

    #[test]
    fn run_agent_node_http_and_fetch_share_captured_http_op() {
        // `node:http` and `fetch` must use the SAME capture point, so a library
        // reaching for either inherits identical policy + record/replay. Here we
        // only assert the surfaces coexist and route through `__chidori_http`
        // (no public `chidori.http`): the actual transport is covered above.
        let out = run_compute_agent(
            "fetch-no-public-http",
            r#"
            import http from "node:http";
            export async function agent(input, chidori) {
                return {
                    fetchInstalled: typeof fetch === "function",
                    headersInstalled: typeof Headers === "function",
                    nodeHttpRequest: typeof http.request === "function",
                    chidoriHttpRemoved: typeof (chidori && chidori.http),
                    captureNative: typeof globalThis.__chidori_http,
                };
            }
            "#,
        );
        assert_eq!(out["fetchInstalled"], serde_json::json!(true));
        assert_eq!(out["headersInstalled"], serde_json::json!(true));
        assert_eq!(out["nodeHttpRequest"], serde_json::json!(true));
        assert_eq!(out["chidoriHttpRemoved"], serde_json::json!("undefined"));
        assert_eq!(out["captureNative"], serde_json::json!("function"));
    }

    #[test]
    fn run_agent_node_url_whatwg_surface() {
        let out = run_compute_agent(
            "node-url",
            r#"
            import { URL, URLSearchParams } from "node:url";
            export async function agent() {
                const u = new URL("https://user:pw@example.com:8443/p/q?a=1&b=2#frag");
                u.searchParams.append("c", "3");
                const rel = new URL("../sibling?x=1", "https://example.com/a/b/c");
                const sp = new URLSearchParams("k=1&k=2&j=hello world");
                return {
                    protocol: u.protocol,
                    hostname: u.hostname,
                    port: u.port,
                    host: u.host,
                    pathname: u.pathname,
                    hash: u.hash,
                    origin: u.origin,
                    username: u.username,
                    getA: u.searchParams.get("a"),
                    search: u.search,
                    href: u.toString(),
                    relHref: rel.toString(),
                    spGetAll: sp.getAll("k"),
                    spHas: sp.has("j"),
                    spToString: sp.toString(),
                };
            }
            "#,
        );
        assert_eq!(out["protocol"], serde_json::json!("https:"));
        assert_eq!(out["hostname"], serde_json::json!("example.com"));
        assert_eq!(out["port"], serde_json::json!("8443"));
        assert_eq!(out["host"], serde_json::json!("example.com:8443"));
        assert_eq!(out["pathname"], serde_json::json!("/p/q"));
        assert_eq!(out["hash"], serde_json::json!("#frag"));
        assert_eq!(out["origin"], serde_json::json!("https://example.com:8443"));
        assert_eq!(out["username"], serde_json::json!("user"));
        assert_eq!(out["getA"], serde_json::json!("1"));
        assert_eq!(out["search"], serde_json::json!("?a=1&b=2&c=3"));
        assert_eq!(
            out["relHref"],
            serde_json::json!("https://example.com/a/sibling?x=1")
        );
        assert_eq!(out["spGetAll"], serde_json::json!(["1", "2"]));
        assert_eq!(out["spHas"], serde_json::json!(true));
        assert_eq!(
            out["spToString"],
            serde_json::json!("k=1&k=2&j=hello+world")
        );
    }

    /// The legacy (`url.parse`/`format`/`resolve`) half of node:url, plus the
    /// file-URL conversions — the surface Node's own `test-url-*` suite pins.
    #[test]
    fn run_agent_node_url_legacy_and_file_surface() {
        let out = run_compute_agent(
            "node-url-legacy",
            // `r##` delimiters: the body contains `"#` (a fragment reference).
            r##"
            import url from "node:url";
            export async function agent() {
                const parsed = url.parse("HTTP://User:PW@www.ExAmPlE.com:8080/a/b?c=d#e");
                const withQuery = url.parse("http://x.com/p?a=1&a=2&b=3", true);
                let scheme = null;
                try { url.fileURLToPath("https://a/b"); } catch (err) { scheme = err.code; }
                let fileHost = null;
                try { url.fileURLToPath("file://nas/a"); } catch (err) { fileHost = err.code; }
                let encodedSlash = null;
                try { url.fileURLToPath("file:///a%2F/"); } catch (err) { encodedSlash = err.code; }
                let badFormat = null;
                try { url.format(0); } catch (err) { badFormat = err.code; }
                return {
                    protocol: parsed.protocol,
                    auth: parsed.auth,
                    host: parsed.host,
                    hostname: parsed.hostname,
                    port: parsed.port,
                    path: parsed.path,
                    query: parsed.query,
                    href: parsed.href,
                    parsedQuery: withQuery.query,
                    format: url.format(parsed),
                    resolveDots: url.resolve("http://a/b/c/d;p?q", "../../g"),
                    resolveProto: url.resolve("http://example.com/a/b", "//other.com/c"),
                    resolveHash: url.resolve("http://a/b/c/d;p?q", "#s"),
                    toPath: url.fileURLToPath("file:///f%C3%B3%C3%B3/a%20b"),
                    toURL: url.pathToFileURL("/dir/a b#c%d").href,
                    trailing: url.pathToFileURL("/dir/").href,
                    scheme, fileHost, encodedSlash, badFormat,
                };
            }
            "##,
        );
        assert_eq!(out["protocol"], serde_json::json!("http:"));
        assert_eq!(out["auth"], serde_json::json!("User:PW"));
        assert_eq!(out["host"], serde_json::json!("www.example.com:8080"));
        assert_eq!(out["hostname"], serde_json::json!("www.example.com"));
        assert_eq!(out["port"], serde_json::json!("8080"));
        assert_eq!(out["path"], serde_json::json!("/a/b?c=d"));
        assert_eq!(out["query"], serde_json::json!("c=d"));
        assert_eq!(
            out["href"],
            serde_json::json!("http://User:PW@www.example.com:8080/a/b?c=d#e")
        );
        assert_eq!(
            out["parsedQuery"],
            serde_json::json!({ "a": ["1", "2"], "b": "3" })
        );
        assert_eq!(
            out["format"],
            serde_json::json!("http://User:PW@www.example.com:8080/a/b?c=d#e")
        );
        assert_eq!(out["resolveDots"], serde_json::json!("http://a/g"));
        assert_eq!(out["resolveProto"], serde_json::json!("http://other.com/c"));
        assert_eq!(
            out["resolveHash"],
            serde_json::json!("http://a/b/c/d;p?q#s")
        );
        assert_eq!(out["toPath"], serde_json::json!("/fóó/a b"));
        assert_eq!(out["toURL"], serde_json::json!("file:///dir/a%20b%23c%25d"));
        assert_eq!(out["trailing"], serde_json::json!("file:///dir/"));
        assert_eq!(out["scheme"], serde_json::json!("ERR_INVALID_URL_SCHEME"));
        assert_eq!(
            out["fileHost"],
            serde_json::json!("ERR_INVALID_FILE_URL_HOST")
        );
        assert_eq!(
            out["encodedSlash"],
            serde_json::json!("ERR_INVALID_FILE_URL_PATH")
        );
        assert_eq!(out["badFormat"], serde_json::json!("ERR_INVALID_ARG_TYPE"));
    }

    #[test]
    fn run_agent_node_assert_surface() {
        let out = run_compute_agent(
            "node-assert",
            r#"
            import assert from "node:assert";
            import strict, { strictEqual as strictEqualNamed } from "node:assert/strict";
            export async function agent() {
                strictEqualNamed(2, 2);
                assert.ok(true);
                assert.equal(1, "1");
                assert.strictEqual(2, 2);
                assert.notStrictEqual(2, 3);
                assert.deepStrictEqual({ a: [1, 2], b: { c: 3 } }, { a: [1, 2], b: { c: 3 } });
                strict.strictEqual(strict, assert.strict);
                assert.throws(() => { throw new TypeError("boom"); }, TypeError);
                let threwOnEqual = false;
                try { assert.strictEqual(1, 2); } catch (e) { threwOnEqual = e.code === "ERR_ASSERTION"; }
                let rejected = false;
                try {
                    await assert.rejects(Promise.reject(new Error("nope")), /nope/);
                    rejected = true;
                } catch { rejected = false; }
                return { threwOnEqual, rejected, name: assert.AssertionError.name };
            }
            "#,
        );
        assert_eq!(out["threwOnEqual"], serde_json::json!(true));
        assert_eq!(out["rejected"], serde_json::json!(true));
        assert_eq!(out["name"], serde_json::json!("AssertionError"));
    }

    #[test]
    fn run_agent_node_os_returns_virtualized_constants() {
        // os values are fixed/virtualized (like process.platform) so runs and
        // record/replay agree byte-for-byte regardless of the host machine.
        let out = run_compute_agent(
            "node-os",
            r#"
            import os from "node:os";
            import { platform, EOL } from "node:os";
            export async function agent() {
                return {
                    platform: os.platform(),
                    namedPlatform: platform(),
                    arch: os.arch(),
                    eol: EOL,
                    tmpdir: os.tmpdir(),
                    totalmem: os.totalmem(),
                    cpus: os.cpus().length,
                };
            }
            "#,
        );
        assert_eq!(out["platform"], serde_json::json!("chidori"));
        assert_eq!(out["namedPlatform"], serde_json::json!("chidori"));
        assert_eq!(out["arch"], serde_json::json!("wasm32"));
        assert_eq!(out["eol"], serde_json::json!("\n"));
        assert_eq!(out["tmpdir"], serde_json::json!("/tmp"));
        assert_eq!(out["totalmem"], serde_json::json!(0));
        assert_eq!(out["cpus"], serde_json::json!(0));
    }
}
