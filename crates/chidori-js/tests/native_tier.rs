//! Differential tests for the template native tier (`src/native.rs`,
//! `native` feature). The tier is a pure performance side effect: every
//! program must produce the same console output, completion value and
//! thrown error with `Vm::native_enabled` on and off.

#![cfg(feature = "native")]

use std::rc::Rc;

use chidori_js::compiler::compile_script;
use chidori_js::{Engine, Value};

/// Run `src` inside a function (so its bindings kernelize) with the tier on
/// or off and capture what a program can observe.
fn run(src: &str, native: bool) -> (bool, Vec<String>, String) {
    let mut e = Engine::new();
    e.vm.native_enabled = native;
    let wrapped = format!("(function () {{ {src} }})();");
    match e.eval(&wrapped) {
        Ok(v) => (true, e.console().to_vec(), e.vm.to_string_lossy(&v)),
        Err(err) => (false, e.console().to_vec(), err),
    }
}

fn same(src: &str) {
    let on = run(src, true);
    let off = run(src, false);
    assert_eq!(on, off, "tier changed behaviour for:\n{src}");
    assert!(on.0, "program failed: {}", on.2);
}

#[test]
fn accumulation_loops() {
    same("let s = 0; for (let i = 0; i < 100000; i++) { s = s + i * 0.5; } return s;");
    same("let s = 0, x = 3; for (let i = 0; i < 5000; i++) { s = s + i / x - i * x; } return s;");
    same("let a = 1, b = 1; for (let i = 0; i < 80; i++) { const t = a + b; a = b; b = t; } return b;");
}

#[test]
fn nested_loops_and_breaks() {
    same(
        "let inside = 0;
         for (let py = 0; py < 40; py++) { for (let px = 0; px < 40; px++) {
           const x0 = px / 20 - 1.5, y0 = py / 20 - 1.0; let x = 0, y = 0, it = 0;
           while (it < 60) { const xx = x * x, yy = y * y; if (xx + yy > 4) break;
             y = 2 * x * y + y0; x = xx - yy + x0; it = it + 1; }
           if (it === 60) inside = inside + 1; } }
         return inside;",
    );
}

/// Every comparison, both polarities, with NaN, ±0 and infinities on
/// either side.
#[test]
fn comparisons_with_special_values() {
    for cmp in ["<", "<=", ">", ">=", "===", "!==", "==", "!="] {
        for v in ["0 / 0", "-0", "0", "1 / 0", "-1 / 0", "1500", "1500.5"] {
            same(&format!(
                "let q = {v}, t = 0, f = 0;
                 for (let i = 0; i < 3000; i++) {{
                   if (q {cmp} i) t = t + 1; else f = f + 1;
                   if (i {cmp} q) t = t + 3; else f = f + 3;
                   if (!(q {cmp} 1500)) f = f + 7;
                 }}
                 return t + ':' + f;"
            ));
        }
    }
}

#[test]
fn special_results() {
    same("let s = 1; for (let i = 0; i < 2000; i++) { s = s * 1.7; } return s;");
    same("let s = 1; for (let i = 0; i < 2000; i++) { s = s / 1.7; } return 1 / s;");
    same("let s = 0, z = 0; for (let i = 0; i < 300; i++) { z = z * -1; s = s + 1 / z; } return s + ':' + 1 / z;");
    same("let s = 5; for (let i = 0; i < 300; i++) { s = s - s / 0; } return s;");
}

/// Loops that leave native code mid-body (element access, calls, `%`) and
/// continue on the interpreter tier.
#[test]
fn exits_to_the_interpreter() {
    same("const a = [1, 2, 3, 4]; let s = 0; for (let i = 0; i < 4000; i++) { s = s + a[i % 4] * i; } return s;");
    same("let s = 0; for (let i = 0; i < 4000; i++) { s = (s + i * 3) % 1000003; } return s;");
    same("let s = 0; for (let i = 0; i < 4000; i++) { s = s + Math.sqrt(i) - (i | 0); } return s;");
    same("let s = ''; for (let i = 0; i < 300; i++) { s = s + i; } return s.length;");
}

/// A long loop crosses many poll returns and re-entries.
#[test]
fn long_loop_crosses_polls() {
    same("let s = 0; for (let i = 0; i < 3000000; i++) { if (i > 2999990) s = s + i; else s = s + 1; } return s;");
}

/// A native infinite loop must still unwind when the interrupt flag is set
/// from another thread.
#[test]
fn native_loop_interrupts() {
    let proto = Rc::new(
        compile_script(
            "(function () { let i = 0; for (;;) { i = i + 1; if (i > 1e300) i = 0; } })();",
        )
        .expect("compiles"),
    );
    let mut engine = Engine::new();
    assert!(engine.vm.native_enabled);
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    engine.vm.interrupt = Some(flag.clone());
    let setter = {
        let flag = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        })
    };
    let func = engine.vm.make_closure(proto, Vec::new());
    let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
    setter.join().expect("setter thread");
    let err = res.expect_err("interrupt must unwind the loop");
    assert!(engine.vm.error_to_string(&err).contains("interrupted"));
}

/// With an op budget installed (every production run) kernels — and so
/// this tier — stay off, and the count is exact either way.
#[test]
fn op_budget_is_unaffected() {
    let src = "(function () { let s = 0; for (let i = 0; i < 50000; i++) { s = s + i * 0.5; } return s; })();";
    let left = |native: bool| {
        let mut e = Engine::new();
        e.vm.native_enabled = native;
        e.vm.op_budget = Some(10_000_000);
        e.eval(src).expect("runs");
        e.vm.op_budget
    };
    assert_eq!(left(true), left(false));
}

#[test]
fn negation_truthiness_and_comparison_values() {
    same("let s = 0, z = 0; for (let i = 0; i < 2000; i++) { z = -z; s = s + 1 / z - -i; } return s + ':' + 1 / z;");
    same("let n = 0, x = 5; for (let i = 0; i < 3000; i++) { x = x - 1; if (x) n = n + 1; if (!x) n = n + 100; } return n;");
    same("let n = 0, q = 0 / 0; for (let i = 0; i < 3000; i++) { if (q) n = n + 1; else n = n + 2; if (i - 1500) n = n + 4; } return n;");
    same("let n = 0; for (let i = 0; i < 3000; i++) { const b = i < 1000; const c = i === 7; if (b) n = n + 1; if (c) n = n + 50; } return n;");
}

/// Randomized numeric loops, tier on versus off. A fixed seed keeps the run
/// reproducible; the generator only emits number-typed locals, so every
/// loop is a kernel candidate.
#[test]
fn random_numeric_loops() {
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let vars = ["a", "b", "c", "d"];
    let consts = [
        "0", "1", "-1", "0.5", "3", "-2.25", "1e300", "(0/0)", "(1/0)", "-0",
    ];
    for _ in 0..400 {
        let mut body = String::new();
        for _ in 0..2 + next(6) {
            let dst = vars[next(4) as usize];
            let lhs = vars[next(4) as usize];
            let rhs = if next(2) == 0 {
                vars[next(4) as usize]
            } else {
                consts[next(consts.len() as u64) as usize]
            };
            let op = ["+", "-", "*", "/"][next(4) as usize];
            let cmp = ["<", "<=", ">", ">=", "===", "!=="][next(6) as usize];
            match next(5) {
                0 => body += &format!("{dst} = {lhs} {op} {rhs};"),
                1 => body += &format!("if ({lhs} {cmp} {rhs}) {dst} = {dst} {op} i;"),
                2 => body += &format!("if ({lhs} {cmp} {rhs}) {dst} = -{lhs}; else {dst} = {rhs};"),
                3 => body += &format!("if ({lhs}) {dst} = {dst} + 1; else {dst} = {rhs} {op} 2;"),
                _ => body += &format!("if ({lhs} {cmp} {rhs}) break;"),
            }
        }
        let n = 300 + next(900);
        let init: Vec<String> = vars
            .iter()
            .map(|v| format!("{v} = {}", consts[next(consts.len() as u64) as usize]))
            .collect();
        same(&format!(
            "let {}; let i = 0; for (i = 0; i < {n}; i++) {{ {body} }} \
             return [a, b, c, d, i].map(x => Object.is(x, -0) ? '-0' : String(x)).join(',');",
            init.join(", ")
        ));
    }
}
