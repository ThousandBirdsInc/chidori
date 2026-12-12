//! TypeScript executes DIRECTLY: the engine parses TypeScript and its
//! compiler lowers the TypeScript AST straight to bytecode. There is no
//! TS→JS transpile step anywhere — these tests hand TypeScript source to the
//! engine and assert on what it computes.

use std::collections::HashMap;

use chidori_js::compiler::{self, ModuleOptions, SourceLang};
use chidori_js::Engine;

/// Evaluate a TypeScript script; return the completion value as a string.
fn ts(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval_ts(src) {
        Ok(v) => e.vm.to_string_lossy(&v),
        Err(err) => panic!("TypeScript failed to run: {err}\n--- source ---\n{src}"),
    }
}

/// Run a module graph; keys are file names, the language comes from each
/// key's extension. The entry's `agent` export is invoked.
fn run_graph(entry: &str, modules: &[(&str, &str)]) -> Result<serde_json::Value, String> {
    let sources: HashMap<String, String> = modules
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut engine = Engine::new();
    let slot = engine.install_entrypoint();
    let mut load = |specifier: &str, _importer: &str| -> Result<(String, String), String> {
        sources
            .get(specifier)
            .map(|src| (specifier.to_string(), src.clone()))
            .ok_or_else(|| format!("unknown module: {specifier}"))
    };
    let entry_src = sources.get(entry).cloned().expect("entry exists");
    engine.run_entrypoint_graph(
        entry,
        &entry_src,
        &serde_json::json!({}),
        &slot,
        "agent",
        &mut load,
    )
}

#[test]
fn type_annotations_generics_and_assertions_are_skipped() {
    let out = ts(r#"
        interface Point { x: number; y: number }
        type Pair<T> = [T, T];
        declare const ambient: string;
        declare function ambientFn(x: number): void;
        function add<T extends number>(a: T, b: T): number { return a + b; }
        const id = <T,>(v: T): T => v;
        let p: Point = { x: 1, y: 2 } as Point;
        const q = <Point>{ x: 10, y: 20 };
        const r = { x: 100, y: 200 } satisfies Point;
        let maybe: Point | undefined = p;
        const pair: Pair<number> = [maybe!.x, id<number>(q.y)];
        function over(a: string): string;
        function over(a: number): number;
        function over(a: any): any { return a; }
        let definite!: number;
        definite = over(r.x);
        function withThis(this: { k: number }, n: number) { return this.k + n; }
        try { throw new Error("e"); } catch (e: unknown) { definite += 1; }
        [add(pair[0], pair[1]), definite, withThis.call({ k: 5 }, 6)].join(",");
    "#);
    assert_eq!(out, "21,101,11");
}

#[test]
fn assignment_through_type_wrappers() {
    let out = ts(r#"
        let a: number | undefined = 1;
        const o: { n?: number, m: number } = { m: 1 };
        (a as number) = 5;
        a! += 2;
        (o.n as any) = 3;
        (<any>o).m ||= 9;
        (o["m"] as number) *= 4;
        a!++;
        ++(o.n as number);
        let b: any, c: any;
        [b!, (c as any)] = [1, 2];
        [a, o.n, o.m, b, c].join(",");
    "#);
    assert_eq!(out, "8,4,4,1,2");
}

#[test]
fn numeric_enum_auto_increments_and_reverse_maps() {
    let out = ts(r#"
        enum Color { Red, Green = 5, Blue, Mask = 1 << 4, Both = Mask | Blue }
        [Color.Red, Color.Green, Color.Blue, Color.Mask, Color.Both,
         Color[0], Color[6], Color[22], Object.keys(Color).length].join(",");
    "#);
    assert_eq!(out, "0,5,6,16,22,Red,Blue,Both,10");
}

#[test]
fn string_and_computed_enum_members() {
    let out = ts(r#"
        const base = 40;
        enum E {
            A = "a",
            B = `b`,
            C = A + "!",
            N = base + 2,
            L = "xyz".length,
            After = 7,
            Next,
            "quoted key" = 1,
        }
        // string members have no reverse mapping; computed ones do
        [E.A, E.B, E.C, E.N, E.L, E.Next, E["quoted key"],
         E[42], E[3], (E as any)["a"], JSON.stringify(Object.keys(E))].join("|");
    "#);
    assert_eq!(
        out,
        r#"a|b|a!|42|3|8|1|N|L||["1","3","7","8","42","A","B","C","N","L","After","Next","quoted key"]"#
    );
}

#[test]
fn enum_declarations_merge_and_const_enums_materialize() {
    let out = ts(r#"
        enum M { A = 1 }
        enum M { B = A + 1, C = M.A + 10 }
        const enum K { X = 3, Y }
        function inner() {
            enum Local { P = "p" }
            return Local.P;
        }
        [M.A, M.B, M.C, M[2], K.X, K.Y, inner()].join(",");
    "#);
    assert_eq!(out, "1,2,11,B,3,4,p");
}

#[test]
fn enum_member_without_initializer_after_computed_is_an_error() {
    let err = compiler::compile_script_lang("enum E { A = 'x'.length, B }", SourceLang::Ts)
        .map(|_| ())
        .expect_err("must not compile");
    assert!(
        err.contains("must have an initializer") || err.contains("initializer"),
        "{err}"
    );
}

#[test]
fn namespaces_export_merge_and_nest() {
    let out = ts(r#"
        namespace Geo {
            const hidden = 2;
            export const unit = 1;
            export function double(n: number) { return n * hidden; }
            export class Box { constructor(public w: number) {} }
            export enum Kind { Square, Round }
            export namespace Deep { export const v = "deep"; }
            export interface OnlyAType { a: number }
        }
        namespace Geo {
            export const again = Geo.unit + 10;
            export namespace Deep { export const w = "merged"; }
        }
        namespace A.B.C { export const leaf = "abc"; }
        namespace TypesOnly { export type T = number; }
        function fn() { return "called"; }
        namespace fn { export const prop = "on-fn"; }
        class Klass {}
        namespace Klass { export const stat = "on-class"; }
        import Alias = Geo.Deep;
        import Leaf = A.B.C.leaf;
        [Geo.unit, Geo.double(21), new Geo.Box(3).w, Geo.Kind.Round, Geo.Kind[0],
         Geo.Deep.v, Geo.Deep.w, Geo.again, (Geo as any).hidden,
         A.B.C.leaf, typeof TypesOnly, fn(), fn.prop, Klass.stat,
         Alias.v, Leaf].join(",");
    "#);
    assert_eq!(
        out,
        "1,42,3,1,Square,deep,merged,11,,abc,undefined,called,on-fn,on-class,deep,abc"
    );
}

#[test]
fn class_features_parameter_properties_abstract_and_declare() {
    let out = ts(r#"
        interface Named { name: string }
        abstract class Base implements Named {
            declare ghost: string;
            abstract area(): number;
            abstract readonly kind: string;
            static count: number = 0;
            protected tag?: string;
            [key: string]: any;
            constructor(public name: string, private readonly scale: number = 2, plain?: number) {
                Base.count++;
                this.seen = plain;
            }
            scaled(n: number): number;
            scaled(n: string): string;
            scaled(n: any): any { return n * this.scale; }
            describe(): string { return `${this.name}:${this.area()}`; }
        }
        class Sq extends Base {
            override readonly kind = "sq";
            private cache: Map<string, number> = new Map();
            constructor(private side: number, name: string, public extra = "x") {
                super(name, 3, 9);
            }
            area(): number { return this.scaled(this.side * this.side); }
        }
        const s = new Sq(2, "s");
        [s.describe(), s.name, (s as any).scale, (s as any).side, s.extra, s.kind,
         Base.count, "ghost" in s, "tag" in s, s.seen,
         Object.keys(s).join("+")].join(",");
    "#);
    assert_eq!(
        out,
        "s:12,s,3,2,x,sq,1,false,true,9,tag+name+scale+seen+kind+cache+side+extra"
    );
}

#[test]
fn parameter_properties_bind_when_super_is_called_from_an_arrow() {
    let out = ts(r#"
        class P { constructor(public base: string) {} }
        class C extends P {
            constructor(public own: string) {
                const init = () => super("b");
                init();
            }
        }
        const c = new C("o");
        c.base + c.own;
    "#);
    assert_eq!(out, "bo");
}

#[test]
fn decorators_free_modern_syntax_passes_through() {
    let out = ts(r#"
        class Stack<T> {
            #items: T[] = [];
            push = (v: T): this => { this.#items.push(v); return this; };
            get size(): number { return this.#items.length; }
            static of<U>(...vs: U[]): Stack<U> { const s = new Stack<U>(); vs.forEach(s.push); return s; }
            *[Symbol.iterator](): Generator<T> { yield* this.#items; }
        }
        async function total(xs: Iterable<number>): Promise<number> {
            let t = 0;
            for (const x of xs) t += x ?? 0;
            return t;
        }
        let result: number = -1;
        total(Stack.of(1, 2, 3)).then((v: number) => { result = v; });
        const st = Stack.of("a", "b");
        const opt: { deep?: { v: number } } = {};
        `${st.size}${[...st].join("")}${opt.deep?.v ?? "none"}`;
    "#);
    assert_eq!(out, "2abnone");
}

#[test]
fn modules_run_ts_directly_with_type_imports_elided() {
    let out = run_graph(
        "main.ts",
        &[
            (
                "main.ts",
                r#"
                import type { Shape } from "./types.ts";
                import { type Meta, area, Kind } from "./shapes.ts";
                import DefaultThing, { OnlyUsedAsType, helper as h } from "./shapes.ts";
                import * as shapes from "./shapes.ts";
                import { Unused } from "./missing-at-runtime.ts";
                export type { Shape };
                export { type Meta };
                let u: Unused | undefined;
                const m: Meta = { label: "m" };
                const s: Shape = { w: 3, h: 4 };
                const t: OnlyUsedAsType = 1;
                export async function agent(input: unknown): Promise<object> {
                    return { area: area(s), kind: Kind.Rect, name: Kind[Kind.Rect],
                             def: DefaultThing.id, h: h(), ns: typeof shapes.area, m: m.label, t, u };
                }
            "#,
            ),
            (
                "./shapes.ts",
                r#"
                import type { Shape } from "./types.ts";
                export interface Meta { label: string }
                export type OnlyUsedAsType = number;
                export enum Kind { Circle, Rect }
                export namespace Util { export const two = 2; }
                export function area(s: Shape): number { return s.w * s.h; }
                export const helper = (): string => "helped";
                export default class DefaultThing { static id: string = "dt"; }
            "#,
            ),
        ],
    )
    .expect("graph runs");
    assert_eq!(
        out,
        serde_json::json!({
            "area": 12, "kind": 1, "name": "Rect", "def": "dt",
            "h": "helped", "ns": "function", "m": "m", "t": 1
        })
    );
}

#[test]
fn module_exports_enums_namespaces_and_drops_type_exports() {
    let compiled = compiler::compile_module_labeled(
        r#"
        interface I { a: number }
        type T = string;
        class Real {}
        export { I, T, Real };
        export type { I as J };
        export enum E { A }
        export namespace N { export const x = 1; }
        export declare const ambient: number;
        export abstract class Abs { abstract m(): void }
        export default interface Dflt { z: number }
        "#,
        Some("mod.ts"),
    )
    .expect("compiles");
    let mut names: Vec<String> = compiled
        .exports
        .iter()
        .filter_map(|e| e.export_name.clone())
        .collect();
    names.sort();
    assert_eq!(names, ["Abs", "E", "N", "Real"]);
    assert!(compiled.requested.is_empty());
}

#[test]
fn ambient_modules_bind_to_globals() {
    let options = ModuleOptions {
        lang: Some(SourceLang::Ts),
        ambient_modules: vec!["host:sdk".to_string()],
    };
    let compiled = compiler::compile_module_with(
        r#"import { hostFn, type HostType } from "host:sdk";
           import other from "./other.ts";
           export const v: HostType = hostFn(other);"#,
        Some("m.ts"),
        &options,
    )
    .expect("compiles");
    assert_eq!(compiled.requested, ["./other.ts"]);
    assert_eq!(compiled.imports.len(), 1);
}

#[test]
fn javascript_modules_keep_unused_imports() {
    // Elision is a TypeScript rule; a JS module links every import.
    let compiled =
        compiler::compile_module_labeled(r#"import { unused } from "./dep.js";"#, Some("m.js"))
            .expect("compiles");
    assert_eq!(compiled.requested, ["./dep.js"]);
    // …and TypeScript syntax is a syntax error in a `.js` module.
    assert!(compiler::compile_module_labeled("const x: number = 1;", Some("m.js")).is_err());
    assert!(compiler::compile_module_labeled("const x: number = 1;", Some("m.ts")).is_ok());
}

#[test]
fn stack_frames_point_into_the_original_typescript() {
    // Types occupy whole lines above the throw; with no transpile step the
    // reported position IS the position in the TypeScript the author wrote.
    let src = "interface Big {\n  a: string;\n  b: number;\n}\ntype Alias = Big | null;\n\nexport async function agent(input: Alias): Promise<void> {\n  const value: Alias = null;\n  throw new Error(\"boom\");\n}\n";
    let err = run_graph("agent.ts", &[("agent.ts", src)]).expect_err("throws");
    assert!(err.contains("boom"), "{err}");
    assert!(
        err.contains("agent.ts:9:"),
        "frame should be line 9 of the .ts: {err}"
    );
}

#[test]
fn export_assignment_and_require_imports_are_rejected_clearly() {
    let e = compiler::compile_module_labeled("const a = 1; export = a;", Some("m.ts"))
        .map(|_| ())
        .expect_err("rejected");
    assert!(e.contains("export default"), "{e}");
    let e = compiler::compile_module_labeled("import fs = require('fs'); fs.x;", Some("m.ts"))
        .map(|_| ())
        .expect_err("rejected");
    assert!(e.contains("import x from"), "{e}");
}

// ── Script bundles (the browser / replay runtime form) ──────────────────────

fn run_bundle(bundle: &str) -> Result<String, String> {
    let proto = compiler::compile_bundle_cached(bundle)?;
    let mut engine = Engine::new();
    let func = engine.vm.make_closure(proto, Vec::new());
    let v = engine
        .vm
        .call(
            chidori_js::Value::Object(func),
            chidori_js::Value::Undefined,
            &[],
        )
        .map_err(|e| engine.vm.error_to_string(&e))?;
    Ok(engine.vm.to_string_lossy(&v))
}

#[test]
fn a_typescript_bundle_is_compiled_directly_from_its_pragma() {
    let options = compiler::ScriptOptions {
        lang: compiler::SourceLang::Ts,
        module_syntax: true,
        ambient_modules: vec!["chidori:agent".into()],
    };
    let header = options.bundle_header();
    assert_eq!(header, "// @chidori-lang ts ambient=chidori:agent\n");
    assert_eq!(compiler::ScriptOptions::from_bundle(&header), options);

    // A host prelude (plain JS) followed by the author's TypeScript, with an
    // ambient SDK import, exports, types, an enum and an async agent.
    let bundle = format!(
        "{header}globalThis.chidori = {{ tag: 'host' }};\n{}",
        r#"
import { chidori } from "chidori:agent";
import type { Whatever } from "chidori:agent";
interface Input { n: number }
enum Mode { Fast = 1, Slow }
export const LIMIT: number = 3;
export function double(x: number): number { return x * 2; }
export async function agent(input: Input): Promise<number> { return double(input.n); }
namespace util { export const sep = "/"; }
[chidori.tag, Mode[2], LIMIT, double(4), typeof agent, util.sep].join(",")
"#
    );
    assert_eq!(run_bundle(&bundle).unwrap(), "host,Slow,3,8,function,/");
    // Top-level declarations are script globals: reachable by later scripts.
}

#[test]
fn a_bundle_without_the_pragma_is_plain_javascript() {
    assert_eq!(
        compiler::ScriptOptions::from_bundle("var x = 1;"),
        compiler::ScriptOptions::default()
    );
    assert_eq!(run_bundle("var x = 20; x + 1").unwrap(), "21");
    assert!(run_bundle("const x: number = 1; x").is_err());
}

#[test]
fn script_bundles_reject_what_needs_a_module_graph() {
    let h = "// @chidori-lang ts ambient=chidori:agent\n";
    let e = run_bundle(&format!("{h}import {{ x }} from './dep';\nx;")).unwrap_err();
    assert!(e.contains("no module graph"), "{e}");
    let e = run_bundle(&format!("{h}export default 1;")).unwrap_err();
    assert!(e.contains("export default"), "{e}");
    let e = run_bundle(&format!("{h}await Promise.resolve(1);")).unwrap_err();
    assert!(e.contains("top-level await"), "{e}");
    // An unused / type-only import from elsewhere is erased like any other.
    assert_eq!(
        run_bundle(&format!(
            "{h}import type {{ T }} from './types';\nconst v: T = 5; v"
        ))
        .unwrap(),
        "5"
    );
}
