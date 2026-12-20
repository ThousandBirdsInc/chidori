//! The worker half of OS isolation — the code that runs in the sandboxed child.
//!
//! The child holds *only* the JavaScript engine. It reads an [`FromParent::Init`]
//! handoff, runs the agent through the ordinary [`run_module`] path, and routes
//! every host op (`chidori.*` effect, captured native, DOM flush, module load)
//! back to the parent over the pipe via [`BrokeredHost`]. It never touches the
//! filesystem, the network, or a clock of its own — those live behind the seam.
//!
//! Before running the agent the worker seals itself in: the `setrlimit` floor
//! ([`super::limits`]) then the best-effort confinement layers — network
//! namespace, Landlock, and the seccomp denylist ([`super::sandbox`]). See
//! `docs/os-isolation-plan.md`.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::path::Path;
use std::rc::Rc;

use serde_json::Value;

use crate::runtime::rust_engine::{run_module, RunHost};

use super::protocol::{read_frame, write_frame, FromChild, FromParent, Outcome};

/// The duplex the worker speaks over: replies/Init arrive on `reader`, calls/Done
/// go out on `writer`. Wrapped in a single cell so the run thread can borrow both
/// for one request/response exchange.
struct WorkerIo<R: Read, W: Write> {
    reader: R,
    writer: W,
}

/// A [`RunHost`] that satisfies every op by a blocking round trip to the parent.
/// Mirrors the engine's existing synchronous dispatch, so to the VM this is
/// indistinguishable from the in-process host.
struct BrokeredHost<R: Read, W: Write> {
    io: Rc<RefCell<WorkerIo<R, W>>>,
    prelude: Option<String>,
}

impl<R: Read, W: Write> RunHost for BrokeredHost<R, W> {
    fn call(&self, op: &str, args: &Value) -> Result<Value, String> {
        let mut io = self.io.borrow_mut();
        let io = &mut *io;
        write_frame(
            &mut io.writer,
            &FromChild::Call {
                op: op.to_string(),
                args: args.clone(),
            },
        )
        .map_err(|e| format!("isolate worker: writing host call `{op}`: {e}"))?;
        let reply: FromParent = read_frame(&mut io.reader)
            .map_err(|e| format!("isolate worker: reading reply for `{op}`: {e}"))?;
        match reply {
            FromParent::Reply(outcome) => outcome.into(),
            FromParent::Init { .. } | FromParent::Prewarm { .. } => {
                Err("isolate worker: unexpected Init/Prewarm while awaiting a reply".to_string())
            }
        }
    }

    fn prelude(&self) -> Option<String> {
        self.prelude.clone()
    }
}

/// The thread that started the worker's run thread and waits for it: while it
/// waits it answers requests (each an acknowledgement channel) to confine
/// itself as the run thread is confined. See [`run_on_thread`].
static PARKED_THREAD: std::sync::Mutex<
    Option<std::sync::mpsc::Sender<std::sync::mpsc::Sender<()>>>,
> = std::sync::Mutex::new(None);

/// The network namespace the worker started in (`threads` self-test only).
#[cfg(target_os = "linux")]
static START_NET_NS: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();

/// Ask the parked thread, if there is one, to apply the per-thread sandbox
/// layers to itself, and wait until it has. Called by [`super::sandbox::apply`]
/// between the run thread's own per-thread layers and the seccomp filter.
fn confine_parked_thread() {
    let parked = PARKED_THREAD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(parked) = parked {
        let (ack, done) = std::sync::mpsc::channel();
        if parked.send(ack).is_ok() {
            let _ = done.recv();
        }
    }
}

/// Run the worker ([`run`]) on a new thread with `stack_bytes` of stack, the
/// way the `chidori __run-worker` entry point does. The network namespace and
/// Landlock bind only the thread that applies them, and this thread shares
/// the run thread's memory, so it does not just wait: when the run thread
/// seals itself this thread applies the same per-thread layers to itself
/// (the seccomp filter is synchronized onto it by the kernel), and only then
/// waits for the run to end.
pub fn run_on_thread(stack_bytes: usize) -> io::Result<()> {
    let (requests, incoming) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<()>>();
    *PARKED_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(requests);
    /// Drops the request channel when the run thread ends, however it ends,
    /// so the loop below cannot wait for a seal that will never come.
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            PARKED_THREAD
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
    }
    let handle = std::thread::Builder::new()
        .name("chidori-cmd".to_string())
        .stack_size(stack_bytes)
        .spawn(|| {
            let _release = Release;
            run()
        })?;
    for ack in incoming {
        super::sandbox::apply_thread_layers();
        let _ = ack.send(());
    }
    handle
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("isolate worker thread panicked")))
}

/// Entry point for the hidden `chidori __run-worker` subcommand: drive the
/// protocol over this process's stdin/stdout. stderr is left untouched for
/// diagnostics — nothing but frames may go to stdout or the stream desyncs.
///
/// This is the only caller that applies the `setrlimit` floor, because the
/// limits are applied to the *current process* — sound only when that process is
/// a dedicated worker. The in-process [`serve`] path (used by tests) must never
/// self-limit, or it would mutate the limits of whatever process is hosting it.
pub fn run() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_inner(stdin.lock(), stdout.lock(), true)
}

/// Run one agent to completion over an arbitrary reader/writer pair *without*
/// applying any per-process resource limits. Factored out of [`run`] so tests
/// can drive the worker over an in-process socket without a subprocess — and
/// without the worker's `setrlimit` floor leaking onto the test process.
#[allow(dead_code)] // Exercised only by tests today; the lib target sees it as dead.
pub fn serve<R: Read + 'static, W: Write + 'static>(reader: R, writer: W) -> io::Result<()> {
    serve_inner(reader, writer, false)
}

/// Shared worker body. `apply_limits` gates the per-process `setrlimit` floor —
/// see [`run`] vs [`serve`].
fn serve_inner<R: Read + 'static, W: Write + 'static>(
    reader: R,
    writer: W,
    apply_limits: bool,
) -> io::Result<()> {
    let io = Rc::new(RefCell::new(WorkerIo { reader, writer }));

    let first: FromParent = {
        let mut guard = io.borrow_mut();
        read_frame(&mut guard.reader)?
    };
    // A pool-spawned worker gets a `Prewarm` frame first: seal the sandbox with
    // the prewarm's limits, walk + compile the module graph (brokered loads,
    // same as a run), answer `Warmed`, then wait for the ordinary `Init`. The
    // sandbox is applied ONCE — before the prewarm compile — so untrusted
    // source is never parsed outside the confinement a run gets, and the later
    // `Init`'s limits are ignored by the already-sealed process.
    let prewarm = match first {
        FromParent::Prewarm {
            entry_path,
            entry_source,
            prelude,
            limits,
        } => Some((entry_path, entry_source, prelude, limits)),
        other => {
            // Not a prewarm: fall through with the frame we already read.
            return serve_run(io, other, apply_limits, false);
        }
    };
    let (warm_path, warm_source, warm_prelude, limits) =
        prewarm.expect("prewarm variant matched above");

    // Slam the resource floor shut, then the confinement layers — before any
    // (agent-authored) source is even parsed, and only in a real worker process
    // (see `serve_inner`'s `apply_limits`; these mutate the *current* process,
    // which is sound only when it is a dedicated worker).
    let sandbox = apply_confinement(apply_limits, &limits);
    relay_sandbox_notes(&sandbox);
    if apply_limits && env_truthy("CHIDORI_ISOLATE_REQUIRE_SANDBOX") && !sandbox.core_confined() {
        let mut guard = io.borrow_mut();
        return write_frame(
            &mut guard.writer,
            &FromChild::Done {
                outcome: Outcome::Err(REQUIRE_SANDBOX_ERROR.to_string()),
            },
        );
    }

    let host: Rc<dyn RunHost> = Rc::new(BrokeredHost {
        io: io.clone(),
        prelude: None,
    });
    let modules = crate::runtime::rust_engine::prewarm_module_graph(
        Path::new(&warm_path),
        &warm_source,
        warm_prelude.as_deref(),
        host,
    )
    .unwrap_or(0); // best-effort: the run path reports real compile errors
    {
        let mut guard = io.borrow_mut();
        match write_frame(
            &mut guard.writer,
            &FromChild::Warmed {
                modules: modules.min(u32::MAX as usize) as u32,
            },
        ) {
            Ok(()) => {}
            // The parent going away mid-prewarm (process exit, pool discard)
            // is this worker's normal end-of-life, not an error to report.
            Err(e) if pipe_gone(&e) => return Ok(()),
            Err(e) => return Err(e),
        }
    }

    let init: FromParent = {
        let mut guard = io.borrow_mut();
        match read_frame(&mut guard.reader) {
            Ok(frame) => frame,
            // EOF while parked: same normal end-of-life as above — the parent
            // exited or discarded this worker without ever assigning a run.
            Err(e) if pipe_gone(&e) => return Ok(()),
            Err(e) => return Err(e),
        }
    };
    serve_run(io, init, false, true)
}

/// Whether an I/O error means the parent's end of the pipe is simply gone —
/// the quiet-shutdown signal for a prewarmed worker that never got a run.
fn pipe_gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

/// The error a worker reports when `CHIDORI_ISOLATE_REQUIRE_SANDBOX` demands
/// confinement the platform can't provide.
const REQUIRE_SANDBOX_ERROR: &str = "isolation sandbox required but the platform's core \
     confinement (seccomp on Linux, Seatbelt on macOS) could not be applied";

/// Apply the rlimit floor + OS sandbox to the current process (a real worker
/// only), returning what stuck. Every layer is best-effort: one that can't be
/// installed degrades isolation but never fails the run, unless the operator
/// demands `CHIDORI_ISOLATE_REQUIRE_SANDBOX`, which the callers check.
fn apply_confinement(
    apply_limits: bool,
    limits: &super::limits::ResourceLimits,
) -> super::sandbox::SandboxOutcome {
    if apply_limits {
        // The `threads` self-test compares every thread's network namespace
        // with the one the worker started in.
        #[cfg(target_os = "linux")]
        if std::env::var_os("CHIDORI_ISOLATE_SELFTEST").is_some() {
            let _ = START_NET_NS.set(std::fs::read_link("/proc/thread-self/ns/net").ok());
        }
        limits.apply_to_self();
        super::sandbox::apply(confine_parked_thread)
    } else {
        super::sandbox::SandboxOutcome::default()
    }
}

/// Print the sandbox degradation notes when verbosity asks for them (see the
/// comment in [`serve_run`] for why they are throttled).
fn relay_sandbox_notes(sandbox: &super::sandbox::SandboxOutcome) {
    if (env_truthy("CHIDORI_VERBOSE") || env_truthy("CHIDORI_ISOLATE_VERBOSE"))
        && !env_truthy("CHIDORI_ISOLATE_SANDBOX_NOTES_QUIET")
    {
        for note in &sandbox.notes {
            eprintln!("isolate worker: sandbox: {note}");
        }
    }
}

/// The run half of the worker: handle the `Init` frame (already read by the
/// caller), sealing the process first unless a prewarm already did
/// (`sealed_by_prewarm`).
fn serve_run<R: Read + 'static, W: Write + 'static>(
    io: Rc<RefCell<WorkerIo<R, W>>>,
    init: FromParent,
    apply_limits: bool,
    sealed_by_prewarm: bool,
) -> io::Result<()> {
    let (entry_path, entry_source, fallback_export, input, prelude, limits) = match init {
        FromParent::Init {
            entry_path,
            entry_source,
            fallback_export,
            input,
            prelude,
            limits,
        } => (
            entry_path,
            entry_source,
            fallback_export,
            input,
            prelude,
            limits,
        ),
        FromParent::Reply(_) | FromParent::Prewarm { .. } => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "isolate worker: expected Init",
            ));
        }
    };

    // Slam the resource floor shut, then the confinement layers — before any agent
    // code runs, and only in a real worker process (see `serve_inner`'s
    // `apply_limits`; these mutate the *current* process, which is sound only when
    // it is a dedicated worker). Every layer is best-effort: one that can't be
    // installed degrades isolation but never fails the run, unless the operator
    // demands `CHIDORI_ISOLATE_REQUIRE_SANDBOX`, in which case a missing seccomp
    // core fails closed. A prewarmed worker sealed itself before compiling
    // (with the same checks — see `serve_inner`) and must not re-apply: rlimits
    // and the sandbox layers are one-shot per process.
    let sandbox = if sealed_by_prewarm {
        let _ = &limits;
        // Already sealed, notes already relayed, REQUIRE_SANDBOX already
        // enforced — reconstructing the outcome is unnecessary because nothing
        // below reads it when `apply_limits` is false.
        super::sandbox::SandboxOutcome::default()
    } else {
        apply_confinement(apply_limits, &limits)
    };
    // Degradation notes (e.g. "landlock not enforced: no kernel support" on
    // older kernels and most containers) are diagnostics, not alarms: printed
    // only under --verbose (CHIDORI_VERBOSE) or CHIDORI_ISOLATE_VERBOSE —
    // unconditional, they were the first line every containerized user ever
    // saw from chidori. Even then they print once per parent process, not
    // once per run: the supervisor marks every worker after its first (see
    // `run_agent_isolated`). Enforcement, as opposed to diagnostics, is
    // CHIDORI_ISOLATE_REQUIRE_SANDBOX below.
    if !sealed_by_prewarm {
        relay_sandbox_notes(&sandbox);
    }
    if apply_limits && env_truthy("CHIDORI_ISOLATE_REQUIRE_SANDBOX") && !sandbox.core_confined() {
        let mut guard = io.borrow_mut();
        return write_frame(
            &mut guard.writer,
            &FromChild::Done {
                outcome: Outcome::Err(REQUIRE_SANDBOX_ERROR.to_string()),
            },
        );
    }

    // Test-only probes: once the sandbox is in place, attempt an operation a given
    // layer must forbid, to prove it does. Gated behind an env var so it is inert
    // in normal operation.
    #[cfg(unix)]
    if apply_limits {
        if let Some(mode) = std::env::var_os("CHIDORI_ISOLATE_SELFTEST") {
            run_selftest(&mode.to_string_lossy(), &sandbox);
        }
    }

    let host: Rc<dyn RunHost> = Rc::new(BrokeredHost {
        io: io.clone(),
        prelude,
    });
    // `run_module` already contains the opcode-budget guard and a `catch_unwind`
    // boundary, so an interpreter panic comes back here as `Err`, not an unwind.
    let outcome: Outcome = match run_module(
        Path::new(&entry_path),
        &entry_source,
        &fallback_export,
        &input,
        host,
    ) {
        Ok(value) => Outcome::Ok(value),
        Err(e) => Outcome::Err(e.to_string()),
    };

    let mut guard = io.borrow_mut();
    write_frame(&mut guard.writer, &FromChild::Done { outcome })
}

/// Whether an env var holds a truthy value (set and not `0`/`off`/`false`/`no`).
fn env_truthy(key: &str) -> bool {
    match std::env::var(key) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !v.is_empty() && !matches!(v.as_str(), "0" | "off" | "false" | "no")
        }
        Err(_) => false,
    }
}

/// Dispatch a sandbox self-test probe (driven by `isolate_limits` integration
/// tests via `CHIDORI_ISOLATE_SELFTEST`). Each probe attempts an operation the
/// named layer must forbid and reports the result on stderr; if the relevant
/// layer wasn't applied in this environment it prints an `*-unavailable` marker
/// so the test can *skip* rather than fail. Always terminates the process.
#[cfg(unix)]
fn run_selftest(mode: &str, sandbox: &crate::runtime::isolate::sandbox::SandboxOutcome) -> ! {
    match mode {
        // seccomp: `socket()` must raise SIGSYS and kill us before it returns.
        "socket" => {
            if !sandbox.seccomp_applied {
                eprintln!("isolate-selftest: seccomp-unavailable");
                std::process::exit(0);
            }
            // SAFETY: `socket` takes scalar args. With the filter active the call
            // never returns (the kernel raises SIGSYS); if it does, the filter
            // failed to block it — a real test failure.
            let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            eprintln!("isolate-selftest: socket-not-blocked (fd={fd})");
            std::process::exit(97);
        }
        // Filesystem-write confinement: creating a file must be denied — by
        // Landlock's read-only policy on Linux, or the Seatbelt `(deny
        // file-write*)` rule on macOS. Distinct from RLIMIT_FSIZE, which blocks
        // the *write*, not the *open*. This is the cross-platform proof that the
        // OS sandbox actually loaded and is enforcing.
        "fs-write" => {
            if !(sandbox.landlock_enforced || sandbox.seatbelt_applied) {
                eprintln!("isolate-selftest: fs-write-confinement-unavailable");
                std::process::exit(0);
            }
            let path = c"/tmp/chidori-fs-write-selftest";
            // SAFETY: `open` takes a valid NUL-terminated path and scalar flags.
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC,
                    0o600,
                )
            };
            if fd >= 0 {
                // SAFETY: closing an fd we just opened.
                unsafe { libc::close(fd) };
                eprintln!("isolate-selftest: fs-write-not-blocked");
                std::process::exit(96);
            }
            let err = std::io::Error::last_os_error();
            eprintln!("isolate-selftest: fs-write-blocked ({err})");
            std::process::exit(0);
        }
        // seccomp: making memory executable must raise SIGSYS. `exec-mprotect`
        // flips a writable anonymous page to executable; `exec-mmap` asks for a
        // fresh anonymous executable page. Either would let corrupted memory
        // become code.
        #[cfg(target_os = "linux")]
        "exec-mprotect" | "exec-mmap" => {
            if !sandbox.seccomp_applied {
                eprintln!("isolate-selftest: seccomp-unavailable");
                std::process::exit(0);
            }
            let prot = if mode == "exec-mmap" {
                libc::PROT_READ | libc::PROT_EXEC
            } else {
                libc::PROT_READ | libc::PROT_WRITE
            };
            // SAFETY: an anonymous private mapping with no address hint; the
            // result is only compared and passed back to `mprotect`.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    prot,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if mode == "exec-mprotect" && p != libc::MAP_FAILED {
                // SAFETY: `p` is the 4096-byte mapping created above.
                unsafe { libc::mprotect(p, 4096, libc::PROT_READ | libc::PROT_EXEC) };
            }
            eprintln!("isolate-selftest: exec-memory-not-blocked");
            std::process::exit(94);
        }
        // The worker's environment must hold no host credential: the
        // supervisor starts it from `worker_env`, not its own environment.
        "env" => {
            let leaked: Vec<String> = std::env::vars_os()
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .filter(|k| {
                    k == "CHIDORI_SECRET_ENV" || k.ends_with("_API_KEY") || k.starts_with("AWS_")
                })
                .collect();
            if leaked.is_empty() {
                eprintln!("isolate-selftest: env-clean");
                std::process::exit(0);
            }
            eprintln!("isolate-selftest: env-leaked {leaked:?}");
            std::process::exit(92);
        }
        // Every thread of the worker — not only the one that applied them —
        // must carry the seccomp filter and be out of the network namespace
        // it started in (each thread's `unshare` makes its own, empty one): a
        // thread left outside is a way around both for code that takes over
        // the process.
        #[cfg(target_os = "linux")]
        "threads" => {
            if !sandbox.seccomp_applied {
                eprintln!("isolate-selftest: seccomp-unavailable");
                std::process::exit(0);
            }
            let start_net = START_NET_NS.get().cloned().flatten();
            let mut tasks = 0;
            for entry in std::fs::read_dir("/proc/self/task")
                .into_iter()
                .flatten()
                .flatten()
            {
                tasks += 1;
                let tid = entry.file_name().to_string_lossy().into_owned();
                let status =
                    std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
                let filtered = status
                    .lines()
                    .any(|l| l.split_whitespace().collect::<Vec<_>>() == ["Seccomp:", "2"]);
                let net = std::fs::read_link(entry.path().join("ns/net")).ok();
                if !filtered || (sandbox.network_isolated && (net.is_none() || net == start_net)) {
                    eprintln!(
                        "isolate-selftest: thread-unconfined (tid {tid}, seccomp {filtered}, \
                         net {net:?}, started in {start_net:?})"
                    );
                    std::process::exit(93);
                }
            }
            eprintln!("isolate-selftest: threads-confined ({tasks} threads)");
            std::process::exit(0);
        }
        other => {
            eprintln!("isolate-selftest: unknown mode `{other}`");
            std::process::exit(95);
        }
    }
}
