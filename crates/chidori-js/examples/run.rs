use chidori_js::Engine;

// Allocator experiment knob, off by default — measured net-negative on this
// suite (fewer instructions on alloc-heavy workloads, but ~9% slower
// wall-clock geomean; see the `mimalloc` feature comment in Cargo.toml).
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // This example is the benchmark driver for the engine's perf gates, so it
    // starts the way the shipped `chidori` binary does: re-exec'd once with
    // glibc's huge-page malloc tunable (see `chidori_js::hugepage_malloc`;
    // CHIDORI_NO_HUGEPAGES=1 measures without it).
    chidori_js::hugepage_malloc::start_with_hugepage_malloc();

    // `run --compile-only <file>` with CHIDORI_CODE_CACHE=<dir>: fill the
    // compiled-code cache for <file> without running it (a deploy step, so
    // the first real run starts from bytecode).
    let compile_only = std::env::args().nth(1).as_deref() == Some("--compile-only");
    let file = std::env::args().nth(if compile_only { 2 } else { 1 }).unwrap();
    let src = std::fs::read_to_string(file).unwrap();
    if compile_only {
        let Some(dir) = std::env::var_os("CHIDORI_CODE_CACHE") else {
            eprintln!("--compile-only needs CHIDORI_CODE_CACHE=<dir>");
            std::process::exit(2);
        };
        if let Err(err) =
            chidori_js::codecache::compile_script_on_disk(&src, std::path::Path::new(&dir))
        {
            println!("ERROR: {err}");
            std::process::exit(1);
        }
        return;
    }
    let mut e = Engine::new();
    // CHIDORI_RUN_OP_BUDGET=<n> installs an op budget, as every production
    // agent run has (the runtime's default is 5e9): budgeted execution
    // counts each op and keeps the unboxed kernel tiers off.
    if let Some(n) = std::env::var("CHIDORI_RUN_OP_BUDGET")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        e.vm.op_budget = Some(n);
    }
    // CHIDORI_NATIVE=0 turns the template native tier off (`native` feature),
    // for same-binary A/B runs.
    #[cfg(feature = "native")]
    if std::env::var("CHIDORI_NATIVE").is_ok_and(|v| v == "0") {
        e.vm.native_enabled = false;
    }
    // CHIDORI_CODE_CACHE=<dir> keeps compiled scripts on disk between runs:
    // a later run of the same source with the same build loads the bytecode
    // instead of compiling it.
    let result = match std::env::var_os("CHIDORI_CODE_CACHE") {
        Some(dir) => e.eval_with_code_cache(&src, std::path::Path::new(&dir)),
        None => e.eval(&src),
    };
    if std::env::var_os("CHIDORI_GC_STATS").is_some() {
        eprintln!(
            "gc: {} collections, {} abandoned, {} objects tracked",
            e.vm.gc_collection_count(),
            e.vm.gc_aborted_count(),
            e.vm.gc_tracked_live()
        );
    }
    #[cfg(feature = "reg-histogram")]
    chidori_js::regstats::report(25);
    match result {
        Ok(v) => {
            for l in e.console() {
                println!("{l}");
            }
            println!("=> {}", e.vm.to_string_lossy(&v));
        }
        Err(err) => {
            for l in e.console() {
                println!("{l}");
            }
            println!("ERROR: {err}");
        }
    }
}
