//! A strict function that only reads `arguments.length` and `arguments[i]`
//! never builds its arguments object: the reads come straight off the
//! frame's argument list. These pins hold those reads to the object's
//! behaviour, and check that any other use of `arguments` (passing it on,
//! writing through it, capturing it in an arrow) still gets a real object.

use chidori_js::Engine;

fn eval_console(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval(src) {
        Ok(_) => e.console().join("\n"),
        Err(err) => format!("ERR: {err}"),
    }
}

#[test]
fn direct_reads_match_the_arguments_object() {
    let out = eval_console(
        r#"
        "use strict";
        function collect(a, b, c) {
          var l = arguments.length - 2, out;
          if (l === 1) out = c;
          else if (l > 1) { out = Array(l); for (var k = 0; k < l; k++) out[k] = arguments[k + 2]; }
          return [l, out, arguments[9], arguments["length"], arguments[-1], arguments[1.5]];
        }
        console.log(JSON.stringify(collect(1, 2)));
        console.log(JSON.stringify(collect(1, 2, 3)));
        console.log(JSON.stringify(collect(1, 2, 3, 4, 5)));
        function* gen() { yield arguments.length; yield arguments[1]; }
        console.log([...gen(5, 6)].join());
        function defaults(a = arguments.length, b = arguments[0]) { return a + "," + b; }
        console.log(defaults(undefined, undefined, 3));
        function reassigned(a) { a = 7; return arguments[0] + "," + a; }
        console.log(reassigned(1));
        "#,
    );
    assert_eq!(
        out,
        [
            "[0,null,null,2,null,null]",
            "[1,3,null,3,null,null]",
            "[3,[3,4,5],null,5,null,null]",
            "2,6",
            "3,undefined",
            "1,7",
        ]
        .join("\n")
    );
}

#[test]
fn lookups_past_the_arguments_reach_the_prototype() {
    let out = eval_console(
        r#"
        "use strict";
        Object.prototype[7] = "proto7";
        function f() { return arguments[7] + "/" + arguments.length + "/" + arguments.toString(); }
        function g() { return arguments[7] + "/" + arguments["toString"].name; }
        console.log(f(1), g(1));
        "#,
    );
    assert_eq!(out, "proto7/1/[object Arguments] proto7/toString");
}

#[test]
fn any_other_use_builds_the_object() {
    let out = eval_console(
        r#"
        "use strict";
        function passed(a) { var n = arguments.length; return n + ":" + Array.prototype.slice.call(arguments).join(); }
        console.log(passed(1, 2, 3));
        function written(a) { var x = arguments[0]; arguments[0] = 9; return x + "," + arguments[0] + "," + a; }
        console.log(written(1));
        function shortened() { var n = arguments.length; arguments.length = 1; return n + "," + arguments.length; }
        console.log(shortened(1, 2, 3));
        function captured(a) { var n = arguments.length; return (() => arguments[1])() + n; }
        console.log(captured(1, 10));
        function destructured() { [arguments[0]] = [5]; return arguments[0]; }
        console.log(destructured(1));
        function called() { return arguments[0](); }
        console.log(called(function () { return this.length; }, 2, 3));
        function strict(a) { a = 7; return arguments[0] + "," + arguments.length; }
        console.log(strict(1));
        "#,
    );
    assert_eq!(
        out,
        ["3:1,2,3", "1,9,1", "3,1", "12", "5", "3", "1,1"].join("\n")
    );
}

#[test]
fn sloppy_functions_keep_the_mapped_object() {
    let out = eval_console(
        r#"
        function mapped(a) { a = 7; return arguments[0] + "," + arguments.length; }
        console.log(mapped(1));
        "#,
    );
    assert_eq!(out, "7,1");
}
