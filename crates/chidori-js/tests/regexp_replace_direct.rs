//! `String.prototype.replace` with an unmodified RegExp runs the matcher
//! directly instead of the `@@replace` → `exec` → match-array protocol. These
//! pins hold the direct path to the protocol's observable behaviour, and check
//! that anything a program could observe the protocol through (a patched
//! `exec`, an own property, a subclass, named groups) still goes the long way.

use chidori_js::Engine;

fn eval_console(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval(src) {
        Ok(_) => e.console().join("\n"),
        Err(err) => format!("ERR: {err}"),
    }
}

#[test]
fn templates_and_replacer_functions_match_the_protocol() {
    let out = eval_console(
        r##"
        console.log("a-b-c".replace(/-/g, "+"));
        console.log("a-b-c".replace(/-/, "+"));
        console.log("john smith".replace(/(\w+)\s(\w+)/, "$2, $1 [$&] $$ $` $'"));
        console.log("abc".replace(/x*/g, "_"));
        console.log("a\u{1F600}b".replace(/(?:)/gu, "-") === "-a-\u{1F600}-b-");
        const seen = [];
        console.log("x1y22".replace(/(\d)(\d)?/g, (...a) => { seen.push(a); return "#"; }));
        console.log(JSON.stringify(seen));
        console.log("abc".replace(/z/g, "!"), "aaa".replaceAll(/a/g, "b"));
        "##,
    );
    assert_eq!(
        out,
        [
            "a+b+c",
            "a+b-c",
            "smith, john [john smith] $  ",
            "_a_b_c_",
            "true",
            "x#y#",
            r#"[["1","1",null,1,"x1y22"],["22","2","2",3,"x1y22"]]"#,
            "abc bbb",
        ]
        .join("\n")
    );
}

#[test]
fn last_index_follows_the_flags() {
    let out = eval_console(
        r#"
        const g = /a/g; g.lastIndex = 2;
        console.log("aaa".replace(g, "b"), g.lastIndex);
        const plain = /a/; plain.lastIndex = 2;
        console.log("aaa".replace(plain, "b"), plain.lastIndex);
        const y = /a/y; y.lastIndex = 1;
        console.log("aaa".replace(y, "b"), y.lastIndex);
        console.log("aba".replace(y, "c"), y.lastIndex);
        y.lastIndex = 1;
        console.log("aba".replace(y, "c"), y.lastIndex);
        const frozen = Object.freeze(/a/g);
        try { "aaa".replace(frozen, "b"); console.log("no throw"); }
        catch (e) { console.log(e instanceof TypeError); }
        "#,
    );
    assert_eq!(
        out,
        ["bbb 0", "baa 2", "aba 2", "abc 3", "aba 0", "true"].join("\n")
    );
}

#[test]
fn observable_customisation_still_uses_the_protocol() {
    let out = eval_console(
        r#"
        const own = /a/g;
        own.exec = function (s) { console.log("own exec"); return null; };
        console.log("aaa".replace(own, "b"));

        class Sub extends RegExp {
          exec(s) { console.log("sub exec"); return super.exec(s); }
        }
        console.log("aaa".replace(new Sub("a"), "b"));

        console.log("2020-01".replace(/(?<y>\d+)-(?<m>\d+)/, "$<m>/$<y>"));
        console.log("ab".replace(/(?<x>a)/, (...a) => typeof a[a.length - 1]));

        const flagged = /a/g;
        Object.defineProperty(flagged, "flags", { value: "" });
        console.log("aaa".replace(flagged, "b"), flagged.lastIndex);

        const orig = RegExp.prototype.exec;
        RegExp.prototype.exec = function (s) { console.log("patched"); return orig.call(this, s); };
        console.log("aaa".replace(/a/, "b"));
        RegExp.prototype.exec = orig;
        console.log("aaa".replace(/a/, "b"));
        "#,
    );
    assert_eq!(
        out,
        [
            "own exec", "aaa", "sub exec", "baa", "01/2020", "objectb", "baa 1", "patched", "baa",
            "baa",
        ]
        .join("\n")
    );
}

#[test]
fn a_replacer_cannot_disturb_the_scan() {
    let out = eval_console(
        r#"
        const re = /a/g;
        console.log("aaa".replace(re, () => { re.lastIndex = 99; return "b"; }), re.lastIndex);
        "#,
    );
    assert_eq!(out, "bbb 99");
}
