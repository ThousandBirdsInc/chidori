//! Behaviour of the paths that were changed to allocate less: short strings
//! built from code units, closures holding their captured cells in place,
//! object spread and `Object.assign` reading a plain source's keys from its
//! shape, regular expressions that make their capture buffer at the first
//! attempt.

use chidori_js::Engine;

fn run(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval(src) {
        Ok(v) => e.vm.to_string_lossy(&v),
        Err(err) => format!("ERR: {err}"),
    }
}

/// The same, collecting after every few allocations (a missing root shows
/// as a wrong answer or a debug assertion).
fn run_stressed(src: &str) -> String {
    let mut e = Engine::new();
    e.vm.set_gc_stress(3);
    match e.eval(src) {
        Ok(v) => e.vm.to_string_lossy(&v),
        Err(err) => format!("ERR: {err}"),
    }
}

#[test]
fn short_strings_from_code_units() {
    // Indexing, charAt, fromCharCode and split give strings equal to
    // literals, whatever their width in UTF-8.
    assert_eq!(
        run(
            r#"const s = "aé日😀z"; [s[0] === "a", s[1] === "é", s[2] === "日",
               s[3] + s[4] === "😀", s.charAt(5) === "z", s[1].length,
               s[3].length, s[3].charCodeAt(0)].join()"#
        ),
        "true,true,true,true,true,1,1,55357"
    );
    // A lone surrogate stays a lone surrogate.
    assert_eq!(
        run(
            r#"const t = "😀"[0]; [t.length, t.charCodeAt(0), t === "\uD83D",
               t + "😀"[1] === "😀"].join()"#
        ),
        "1,55357,true,true"
    );
    // At and past the inline capacity (14 bytes of UTF-8), in both arms.
    assert_eq!(
        run(
            r#"const a = String.fromCharCode(...Array.from({length: 14}, () => 97));
               const b = String.fromCharCode(...Array.from({length: 15}, () => 97));
               const c = String.fromCharCode(0x65e5, 0x672c, 0x8a9e, 0x65e5, 0x672c);
               const d = String.fromCharCode(0x65e5, 0x672c, 0x8a9e, 0x65e5);
               [a === "a".repeat(14), b === "a".repeat(15), c === "日本語日本",
                d === "日本語日", c.length, d.length, String.fromCharCode() === ""].join()"#
        ),
        "true,true,true,true,5,4,true"
    );
    // Used as property keys, they find the same properties as literals.
    assert_eq!(
        run(r#"const o = {é: 1, 日本: 2, x: 3}; const k = "é日本x";
               [o[k[0]], o[k[1] + k[2]], o[k[3]]].join()"#),
        "1,2,3"
    );
}

#[test]
fn closures_capturing_few_and_many_cells() {
    let src = r#"
        function make(n) {
          let a = 1, b = 2, c = 3, d = 4, e = 5;
          const fs = [
            () => 0,
            () => a,
            () => a + b,
            () => a + b + c,
            () => a + b + c + d + e,
            (v) => { a = v; b = v; c = v; d = v; e = v; },
          ];
          return fs;
        }
        const out = [];
        for (let i = 0; i < 50; i++) {
          const fs = make(i);
          // Allocate between creation and use.
          const junk = Array.from({length: 20}, (_, j) => ({j}));
          out.push([fs[0](), fs[1](), fs[2](), fs[3](), fs[4]()].join(":"));
          fs[5](i);
          out.push([fs[1](), fs[2](), fs[3](), fs[4]()].join(":") + junk.length);
        }
        out.slice(0, 2).concat(out.slice(-2)).join(" ")
    "#;
    let want = "0:1:3:6:15 0:0:0:020 0:1:3:6:15 49:98:147:24520";
    assert_eq!(run(src), want);
    assert_eq!(run_stressed(src), want);
    // Nested closures reach a grandparent's cells through upvalues.
    let nested = r#"
        function outer() {
          let x = 1, y = 2, z = 3;
          return function mid() {
            let w = 4;
            return () => { x++; return x + y + z + w; };
          };
        }
        const f = outer()();
        [f(), f(), f()].join()
    "#;
    assert_eq!(run(nested), "11,12,13");
    assert_eq!(run_stressed(nested), "11,12,13");
}

#[test]
fn spread_and_assign_of_plain_and_other_sources() {
    // Plain sources (keys from the shape) and the general cases (index
    // keys, symbols, getters, non-enumerable properties) agree.
    let src = r#"
        const sym = Symbol("s");
        const plain = {a: 1, b: 2, c: 3};
        const withIdx = {a: 1, 0: "z", b: 2};
        const withSym = {a: 1, [sym]: 2};
        const hidden = Object.defineProperty({a: 1}, "h", {value: 9, enumerable: false});
        const getters = {a: 1, get b() { return this.a + 10; }};
        const r = [];
        for (const s of [plain, withIdx, withSym, hidden, getters]) {
          const x = {...s};
          const y = Object.assign({}, s);
          r.push(JSON.stringify(x) + "|" + JSON.stringify(y) + "|" +
                 (x[sym] === s[sym]) + (y[sym] === s[sym]));
        }
        r.join(" ")
    "#;
    assert_eq!(
        run(src),
        r#"{"a":1,"b":2,"c":3}|{"a":1,"b":2,"c":3}|truetrue {"0":"z","a":1,"b":2}|{"0":"z","a":1,"b":2}|truetrue {"a":1}|{"a":1}|truetrue {"a":1}|{"a":1}|truetrue {"a":1,"b":11}|{"a":1,"b":11}|truetrue"#
    );
    // A getter that deletes or adds keys on its own object: keys are those
    // the source had when the copy began, as before.
    let mutate = r#"
        const s = {a: 1, get b() { delete this.c; this.d = 4; return 2; }, c: 3};
        const t = {a: 1, get b() { delete this.c; this.d = 4; return 2; }, c: 3};
        const x = {...s};
        const y = Object.assign({}, t);
        JSON.stringify(x) + " " + JSON.stringify(y) + " " + Object.keys(s).join()
    "#;
    assert_eq!(run(mutate), r#"{"a":1,"b":2} {"a":1,"b":2} a,b,d"#);
    // Assigning into a target with a setter.
    assert_eq!(
        run(r#"const log = [];
               const t = {set a(v) { log.push(v); }};
               Object.assign(t, {a: 1}, {a: 2, b: 3});
               log.join() + " " + t.b"#),
        "1,2 3"
    );
}

#[test]
fn regexp_searches_with_and_without_matches() {
    assert_eq!(
        run(r#"const r = [];
               for (const s of ["", "xyz", "xxab12", "ab", "zzzab9ab8"]) {
                 const m = /a(b)(\d)?/.exec(s);
                 r.push(m ? m.index + ":" + m.join("/") : "-");
                 r.push(s.replace(/b(\d)/g, "[$1]"));
               }
               r.join(" ")"#),
        "-  - xyz 2:ab1/b/1 xxa[1]2 0:ab/b/ ab 3:ab9/b/9 zzza[9]a[8]"
    );
    // A global search that fails, then one that matches, on the same object.
    assert_eq!(
        run(
            r#"const re = /(\d+)/g; const a = re.exec("abc"); re.lastIndex = 0;
               const b = re.exec("a12b"); String(a) + " " + b.join() + " " + re.lastIndex"#
        ),
        "null 12,12 3"
    );
}
