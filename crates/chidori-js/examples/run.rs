use chidori_js::Engine;

// Allocator experiment knob, off by default — measured net-negative on this
// suite (fewer instructions on alloc-heavy workloads, but ~9% slower
// wall-clock geomean; see the `mimalloc` feature comment in Cargo.toml).
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let src = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let mut e = Engine::new();
    // CHIDORI_CODE_CACHE=<dir> keeps compiled scripts on disk between runs.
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
