//! Dynamic register-op frequency instrumentation (feature `reg-histogram`).
//!
//! Compiled only with the `reg-histogram` Cargo feature; in the default
//! build neither this module nor its one call site in the register loop
//! exists. With it on, every op the register loop executes is counted by
//! SITE (the address of the op in its function's code), together with the
//! site executed just before it, so a report can rank ops, adjacent op
//! pairs and (with `CHIDORI_REG_DUMP=<file>`) every site with its operands,
//! the function named with its code's address (`name#addr@pc`).
//!
//! Pure instrumentation: it reads nothing but the op and never changes what
//! runs.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::reg::ROp;

#[derive(Default)]
struct Hist {
    total: u64,
    /// Site address -> (count, variant name, `function@pc: op`).
    sites: HashMap<usize, (u64, &'static str, String)>,
    pairs: HashMap<(usize, usize), u64>,
    prev: usize,
}

thread_local! {
    static HIST: RefCell<Hist> = RefCell::new(Hist::default());
}

fn variant(op: &ROp) -> &'static str {
    let dbg = format!("{op:?}");
    let end = dbg
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(dbg.len());
    Box::leak(dbg[..end].to_string().into_boxed_str())
}

/// Record one executed register op of function `func` at index `pc`.
#[inline]
pub fn record(op: &ROp, func: &str, pc: usize) {
    let addr = op as *const ROp as usize;
    HIST.with(|h| {
        let mut h = h.borrow_mut();
        h.total += 1;
        let e = h.sites.entry(addr).or_insert_with(|| {
            // The code's base address tells apart functions that share a
            // (minified) name.
            let base = addr - pc * std::mem::size_of::<ROp>();
            (0, variant(op), format!("{func}#{base:x}@{pc}: {op:?}"))
        });
        e.0 += 1;
        let prev = h.prev;
        if prev != 0 {
            *h.pairs.entry((prev, addr)).or_insert(0) += 1;
        }
        h.prev = addr;
    });
}

/// Print the `top` ops and adjacent pairs to stderr.
pub fn report(top: usize) {
    HIST.with(|h| {
        let h = h.borrow();
        let total = h.total.max(1);
        let pct = |n: u64| 100.0 * n as f64 / total as f64;
        eprintln!("== register ops executed: {}", h.total);
        let mut ops: HashMap<&str, u64> = HashMap::new();
        for (n, name, _) in h.sites.values() {
            *ops.entry(name).or_insert(0) += n;
        }
        let mut ops: Vec<_> = ops.into_iter().collect();
        ops.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        eprintln!("== top ops");
        for (name, n) in ops.iter().take(top) {
            eprintln!("{n:>12} {:>5.1}%  {name}", pct(*n));
        }
        let mut pairs: HashMap<(&str, &str), u64> = HashMap::new();
        for ((a, b), n) in &h.pairs {
            *pairs.entry((h.sites[a].1, h.sites[b].1)).or_insert(0) += n;
        }
        let mut pairs: Vec<_> = pairs.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        eprintln!("== top adjacent pairs");
        for ((a, b), n) in pairs.iter().take(top) {
            eprintln!("{n:>12} {:>5.1}%  {a} ; {b}", pct(*n));
        }
        // `CHIDORI_REG_DUMP=<file>`: every site (`S count text`) and every
        // site pair (`P count first second`), tab-separated, for offline
        // analysis.
        if let Some(path) = std::env::var_os("CHIDORI_REG_DUMP") {
            let mut out = String::new();
            let mut sites: Vec<_> = h.sites.values().collect();
            sites.sort_by(|a, b| b.0.cmp(&a.0).then(a.2.cmp(&b.2)));
            for (n, _, text) in sites {
                out.push_str(&format!("S\t{n}\t{text}\n"));
            }
            let mut sp: Vec<_> = h
                .pairs
                .iter()
                .map(|((a, b), n)| (*n, &h.sites[a].2, &h.sites[b].2))
                .collect();
            sp.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)).then(a.2.cmp(b.2)));
            for (n, a, b) in sp {
                out.push_str(&format!("P\t{n}\t{a}\t{b}\n"));
            }
            if let Err(e) = std::fs::write(&path, out) {
                eprintln!("CHIDORI_REG_DUMP: {e}");
            }
        }
    });
}
