//! The on-disk compiled-code cache (`src/codecache.rs`): a script read back
//! from the cache behaves exactly as one compiled from source, and anything
//! wrong with a cache file means "compile from source", never an error.

use chidori_js::codecache::{decode, encode};
use chidori_js::compiler::compile_script;
use chidori_js::{Engine, Value};
use std::rc::Rc;

/// One program touching the things the encoding has to carry: nested and
/// never-called functions, closures, classes, generators, async functions,
/// object-literal templates, template literals, regular expressions, BigInt,
/// a string with an unpaired surrogate, switch and try/catch/finally,
/// `typeof` tests, `arguments`, destructuring and default parameters.
const PROGRAM: &str = r##"
var out = [];
function never(a) { function inner() { return a + 1; } return inner; }
function counter() { var n = 0; return function () { n += 1; return n; }; }
var c = counter(); c(); out.push(c());
class P { constructor(x) { this.x = x; } get d() { return this.x * 2; } static of(x) { return new P(x); } #h = 7; h() { return this.#h; } }
class Q extends P { constructor(x) { super(x + 1); } d2() { return super.d + 1; } }
out.push(P.of(3).d, new Q(3).d2(), new P(1).h());
function* g(n) { for (var i = 0; i < n; i++) yield i * i; }
out.push([...g(4)].join("-"));
var o = { a: 1, b: "two", c: [3], d: { e: 4 } };
out.push(JSON.stringify(o), `t${o.a}-${o.b}`);
out.push("a1b22".replace(/\d+/g, function (m) { return "<" + m + ">"; }));
out.push(String(10n ** 20n), "\uD83D".length, "\uD83D".charCodeAt(0));
function sw(x) { switch (typeof x) { case "number": return "n"; case "string": return "s"; default: return "?"; } }
out.push(sw(1) + sw("a") + sw(null));
function tf() { try { throw new Error("boom"); } catch (e) { return e.message; } finally { out.push("fin"); } }
out.push(tf());
function args() { "use strict"; return arguments.length + ":" + arguments[1]; }
out.push(args(1, 2, 3));
function dflt({ a, b = 2 } = {}, ...rest) { return a + b + rest.length; }
out.push(dflt({ a: 1 }, 9, 9));
var later = "";
Promise.resolve(5).then(function (v) { later = "p" + v; });
(async function () { out.push("async"); })();
out.join("|")
"##;

fn run(proto: chidori_js::bytecode::FuncProto) -> String {
    let mut e = Engine::new();
    let f = e.vm.make_closure(Rc::new(proto), Vec::new());
    let v =
        e.vm.call_entry(Value::Object(f), Value::Undefined, &[])
            .unwrap_or_else(|err| panic!("threw: {}", e.vm.error_to_string(&err)));
    let _ = e.vm.run_jobs_until_blocked();
    let later = e.eval("later").map(|v| e.vm.to_string_lossy(&v));
    format!("{} / {:?}", e.vm.to_string_lossy(&v), later)
}

#[test]
fn a_decoded_script_behaves_as_the_compiled_one() {
    let fresh = compile_script(PROGRAM).expect("compiles");
    let bytes = encode(&fresh, PROGRAM).expect("encodes");
    let cached = decode(&bytes, PROGRAM).expect("decodes");
    let expected = run(fresh);
    assert!(expected.contains("fin|boom"), "program ran: {expected}");
    assert_eq!(run(cached), expected);
}

#[test]
fn errors_from_a_decoded_script_keep_their_positions() {
    let src = "function f() {\n  return undefinedName + 1;\n}\nf();";
    let stack_of = |proto| {
        let mut e = Engine::new();
        let f = e.vm.make_closure(Rc::new(proto), Vec::new());
        let err =
            e.vm.call_entry(Value::Object(f), Value::Undefined, &[])
                .expect_err("throws");
        e.vm.error_to_string(&err)
    };
    let fresh = compile_script(src).unwrap();
    let cached = decode(&encode(&fresh, src).unwrap(), src).unwrap();
    let expected = stack_of(fresh);
    assert!(expected.contains("undefinedName"), "{expected}");
    assert_eq!(stack_of(cached), expected);
}

#[test]
fn a_cache_file_is_rejected_for_other_source_or_damage() {
    let proto = compile_script(PROGRAM).unwrap();
    let bytes = encode(&proto, PROGRAM).unwrap();
    assert!(decode(&bytes, "1 + 1").is_none(), "different source");
    assert!(
        decode(&bytes[..bytes.len() - 1], PROGRAM).is_none(),
        "truncated"
    );
    assert!(decode(&bytes[..10], PROGRAM).is_none(), "header only");
    assert!(decode(b"", PROGRAM).is_none(), "empty");
    for at in [0, 9, 20, 40, bytes.len() / 2, bytes.len() - 1] {
        let mut bad = bytes.clone();
        bad[at] ^= 0x40;
        assert!(decode(&bad, PROGRAM).is_none(), "flipped byte {at}");
    }
}

#[test]
fn the_directory_is_filled_once_and_survives_garbage() {
    let dir = std::env::temp_dir().join(format!("chidori-js-code-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let entries = |d: &std::path::Path| {
        std::fs::read_dir(d)
            .map(|rd| rd.flatten().map(|e| e.path()).collect::<Vec<_>>())
            .unwrap_or_default()
    };

    let eval = |src: &str| {
        let mut e = Engine::new();
        let v = e.eval_with_code_cache(src, &dir).expect("runs");
        e.vm.to_string_lossy(&v)
    };
    let first = eval(PROGRAM);
    let files = entries(&dir);
    assert_eq!(files.len(), 1, "one cache file per script");
    let written = std::fs::read(&files[0]).unwrap();
    assert_eq!(eval(PROGRAM), first, "second run, from the cache");
    assert_eq!(
        std::fs::read(&files[0]).unwrap(),
        written,
        "a hit rewrites nothing"
    );

    // A damaged file is replaced by a fresh compile.
    std::fs::write(&files[0], b"not a cache file").unwrap();
    assert_eq!(eval(PROGRAM), first);
    assert_eq!(std::fs::read(&files[0]).unwrap(), written);

    // A syntax error is reported as usual and caches nothing.
    let mut e = Engine::new();
    assert!(e.eval_with_code_cache("var = ;", &dir).is_err());
    assert_eq!(entries(&dir).len(), 1);

    // An unwritable location still runs the script.
    let mut e = Engine::new();
    let v = e
        .eval_with_code_cache("6 * 7", std::path::Path::new("/proc/no-such-dir/cache"))
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "42");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Compiling the same source twice gives the same bytes, so a cache file
/// depends only on the source and the build.
#[test]
fn compiling_twice_encodes_the_same_bytes() {
    let a = encode(&compile_script(PROGRAM).unwrap(), PROGRAM).unwrap();
    let b = encode(&compile_script(PROGRAM).unwrap(), PROGRAM).unwrap();
    assert!(a == b, "script encodings differ");

    // A module's top-level bindings (its stable cells) come from a map
    // whose order varies from one compile to the next.
    let mut src = String::new();
    for i in 0..64 {
        src.push_str(&format!("let v{i} = {i};\n"));
    }
    src.push_str("export function sum() { return v0 + v63; }\n");
    let module = |src: &str| {
        let m = chidori_js::compiler::compile_module(src).expect("compiles");
        encode(&m.proto, src).expect("encodes")
    };
    let first = module(&src);
    for _ in 0..4 {
        assert!(module(&src) == first, "module encodings differ");
    }
}

/// A function with many string constants keeps one entry per distinct
/// string, at its first use.
#[test]
fn string_constants_are_deduplicated_in_long_tables() {
    let mut body = String::new();
    for round in 0..2 {
        for i in 0..40 {
            body.push_str(&format!("o.p{i} = {round};\n"));
        }
    }
    let src = format!("var o = {{}};\n{body}o.p0 + o.p39");
    let proto = compile_script(&src).unwrap();
    let strings: Vec<String> = proto
        .consts
        .iter()
        .filter_map(|k| match k {
            chidori_js::bytecode::Const::String(s) => Some(s.as_str().to_string()),
            _ => None,
        })
        .collect();
    let mut distinct = strings.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(strings.len(), distinct.len(), "duplicates in {strings:?}");
    for i in 0..40 {
        assert!(strings.contains(&format!("p{i}")), "p{i} missing");
    }
    let mut e = Engine::new();
    let v = e.eval(&src).unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "2");
}

/// Calls the compiler expands in place: small helpers called directly, a
/// helper reading a captured variable, a callee that throws from inside
/// the copy, and a binding reassigned so the guard turns the copy down.
const INLINED: &str = r##"
var out = [];
function outer() {
    var k = 3;
    function add(a, b) { return a + b; }
    function scale(x) { return x * k; }
    function check(x) { if (x > 1e9) throw new RangeError("big " + x); return x; }
    var acc = 0;
    for (var i = 0; i < 200; i++) acc = check(add(acc, scale(i)) % 100003);
    out.push(acc);
    k = 5;
    out.push(scale(7));
    var f = function (x) { return x + 1; };
    var s = 0;
    for (var j = 0; j < 50; j++) { s = f(s); if (j === 20) f = function (x) { return x + 10; }; }
    out.push(s);
    try { check(2e9); } catch (e) { out.push(e.message); }
    return out.join(",");
}
function thrower() {
    function deep(x) { return x.missing.field; }
    function mid(x) { return deep(x) + 1; }
    var s = "";
    for (var i = 0; i < 3; i++) {
        try { mid(i < 2 ? { missing: { field: i } } : {}); } catch (e) { s = e.stack; }
    }
    return s;
}
"##;

/// Every expanded call's function, as the const path to it from the root.
fn inline_callees(root: &chidori_js::bytecode::FuncProto) -> Vec<(Vec<u32>, usize, Option<Vec<u32>>)> {
    use chidori_js::bytecode::{Const, FuncProto};
    use std::collections::HashMap;
    fn paths(p: &FuncProto, at: &mut Vec<u32>, out: &mut HashMap<usize, Vec<u32>>) {
        for (i, k) in p.consts.iter().enumerate() {
            if let Const::Func(c) = k {
                at.push(i as u32);
                out.insert(Rc::as_ptr(c.get()) as usize, at.clone());
                paths(c.get(), at, out);
                at.pop();
            }
        }
    }
    let mut by_ptr = HashMap::new();
    paths(root, &mut Vec::new(), &mut by_ptr);
    let mut sites = Vec::new();
    fn walk(
        p: &FuncProto,
        at: &mut Vec<u32>,
        by_ptr: &HashMap<usize, Vec<u32>>,
        sites: &mut Vec<(Vec<u32>, usize, Option<Vec<u32>>)>,
    ) {
        if let Some(reg) = &p.reg {
            for (n, s) in reg.inlines.iter().enumerate() {
                let callee = s
                    .callee()
                    .and_then(|c| by_ptr.get(&(Rc::as_ptr(c) as usize)).cloned());
                sites.push((at.clone(), n, callee));
            }
        }
        for (i, k) in p.consts.iter().enumerate() {
            if let Const::Func(c) = k {
                at.push(i as u32);
                walk(c.get(), at, by_ptr, sites);
                at.pop();
            }
        }
    }
    walk(root, &mut Vec::new(), &by_ptr, &mut sites);
    sites
}

/// A script read back from the cache keeps its expanded calls, each
/// naming the same function a fresh compile's does (a decoded program
/// used to have none, and ran every such call as a call).
#[test]
fn a_decoded_script_keeps_its_expanded_calls() {
    let src = format!("{INLINED}\nouter()");
    let fresh = compile_script(&src).unwrap();
    let cached = decode(&encode(&fresh, &src).unwrap(), &src).unwrap();
    let want = inline_callees(&fresh);
    assert!(
        want.iter().filter(|s| s.2.is_some()).count() >= 3,
        "the program expands calls: {want:?}"
    );
    assert_eq!(inline_callees(&cached), want);
}

#[test]
fn expanded_calls_from_the_cache_behave_as_compiled() {
    let src = format!("{INLINED}\nouter()");
    let fresh = compile_script(&src).unwrap();
    let cached = decode(&encode(&fresh, &src).unwrap(), &src).unwrap();
    let expected = run(fresh);
    assert!(expected.contains("big 2000000000"), "{expected}");
    assert_eq!(run(cached), expected);

    // A throw inside an expanded copy reports the callee's frames.
    let src = format!("{INLINED}\nthrower()");
    let fresh = compile_script(&src).unwrap();
    let cached = decode(&encode(&fresh, &src).unwrap(), &src).unwrap();
    let expected = run(fresh);
    assert!(expected.contains("deep") && expected.contains("mid"), "{expected}");
    assert_eq!(run(cached), expected);
}
