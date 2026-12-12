//! Proves the headline capability: real React 18 + react-dom/server execute on
//! the pure-Rust engine, and their output mounts into the journaled DOM where it
//! can be tested with ordinary DOM queries. The bundles are vendored under
//! `examples/react_assets/`.

use chidori_js::dom::DomHandle;
use chidori_js::Engine;

#[must_use]
fn load_react(engine: &mut Engine) -> DomHandle {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/react_assets");
    let react = std::fs::read_to_string(format!("{dir}/react.js")).expect("react.js vendored");
    let server =
        std::fs::read_to_string(format!("{dir}/react-dom-server.js")).expect("server vendored");
    let dom = engine.install_dom();
    // UMD bundles resolve the global via `self` / `global`.
    engine
        .eval("globalThis.self=globalThis; globalThis.global=globalThis;")
        .unwrap();
    engine.eval(&react).expect("react evaluates");
    engine.eval(&server).expect("react-dom/server evaluates");
    dom
}

#[test]
fn react_globals_are_present() {
    let mut e = Engine::new();
    let _dom = load_react(&mut e);
    let ce = e.eval("typeof React.createElement").unwrap();
    assert_eq!(e.vm.to_string_lossy(&ce), "function");
    let rs = e
        .eval("typeof ReactDOMServer.renderToStaticMarkup")
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&rs), "function");
}

#[test]
fn react_renders_function_components_to_markup() {
    let mut e = Engine::new();
    let _dom = load_react(&mut e);
    let out = e
        .eval(
            r#"
            const h = React.createElement;
            function Item({ text }) { return h('li', { className: 'feat' }, text); }
            function Card() {
                return h('div', { className: 'card' },
                    h('h2', null, 'Pro'),
                    h('ul', null,
                        h(Item, { text: 'A' }),
                        h(Item, { text: 'B' }),
                        h(Item, { text: 'C' })));
            }
            ReactDOMServer.renderToStaticMarkup(h(Card));
        "#,
        )
        .unwrap();
    assert_eq!(
        e.vm.to_string_lossy(&out),
        "<div class=\"card\"><h2>Pro</h2><ul>\
         <li class=\"feat\">A</li><li class=\"feat\">B</li><li class=\"feat\">C</li></ul></div>"
    );
}

#[test]
fn react_output_mounts_into_dom_and_is_testable() {
    // The agent's loop: render React → mount into the journaled DOM → assert via
    // DOM queries (this is exactly what the react_agent_demo does).
    let mut e = Engine::new();
    let _dom = load_react(&mut e);
    let out = e
        .eval(
            r#"
            const h = React.createElement;
            function App() {
                return h('div', { className: 'card' },
                    h('h2', null, 'Pro'),
                    h('div', { className: 'price' }, '$29/mo'),
                    h('ul', null, h('li', null, 'A'), h('li', null, 'B'), h('li', null, 'C')),
                    h('button', null, 'Subscribe'));
            }
            const root = document.createElement('div');
            document.body.appendChild(root);
            root.innerHTML = ReactDOMServer.renderToStaticMarkup(h(App));
            const txt = root.textContent;
            [
                root.querySelector('h2').textContent,
                /\$\d/.test(txt),
                root.querySelectorAll('li').length,
                root.querySelector('button').textContent === 'Subscribe',
            ].join('|')
        "#,
        )
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&out), "Pro|true|3|true");
}

#[test]
fn use_state_initial_render_works_in_ssr() {
    // Hooks run on the server for the initial render (no updates, but state init
    // and the returned tree must render).
    let mut e = Engine::new();
    let _dom = load_react(&mut e);
    let out = e
        .eval(
            r#"
            const h = React.createElement;
            function Counter() {
                const [n] = React.useState(7);
                return h('span', null, 'count: ' + n);
            }
            ReactDOMServer.renderToStaticMarkup(h(Counter));
        "#,
        )
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&out), "<span>count: 7</span>");
}

#[test]
fn jsx_executes_directly_against_the_classic_runtime() {
    use chidori_js::compiler::SourceLang;
    let jsx = r#"
        function App(props) {
            return (
                <div className="card">
                    <h2>{props.title}</h2>
                    <ul>{props.items.map(function (t) { return <li>{t}</li>; })}</ul>
                    <button>Subscribe</button>
                </div>
            );
        }
        globalThis.App = App;
    "#;
    // No transpile step: the JSX source itself is compiled and run.
    let mut e = Engine::new();
    let _dom = load_react(&mut e);
    e.eval_lang(jsx, SourceLang::Jsx).unwrap();
    let out = e
        .eval("ReactDOMServer.renderToStaticMarkup(React.createElement(globalThis.App, { title: 'Pro', items: ['A','B'] }))")
        .unwrap();
    let html = e.vm.to_string_lossy(&out);
    assert!(html.contains("<div class=\"card\">"), "got: {html}");
    assert!(html.contains("<h2>Pro</h2>"), "got: {html}");
    assert!(html.contains("<li>A</li><li>B</li>"), "got: {html}");
    assert!(html.contains("<button>Subscribe</button>"), "got: {html}");
}

#[test]
fn tsx_executes_directly() {
    use chidori_js::compiler::SourceLang;
    let tsx = r#"
        interface Props { label: string; }
        function Tag(props: Props): JSX.Element {
            const n: number = 3;
            return <span data-n={n}>{props.label}</span>;
        }
        globalThis.App = Tag;
    "#;
    let mut e = Engine::new();
    let _dom = load_react(&mut e);
    e.eval_lang(tsx, SourceLang::Tsx).unwrap();
    let out = e
        .eval("ReactDOMServer.renderToStaticMarkup(React.createElement(globalThis.App, { label: 'hi' }))")
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&out), "<span data-n=\"3\">hi</span>");
}

#[test]
fn jsx_fragments_spreads_text_and_entities_render() {
    use chidori_js::compiler::SourceLang;
    let tsx = r#"
        const Row = ({ a, b }: { a: string; b: string }) => <td>{a}/{b}</td>;
        const ns = { Row };
        function App() {
            const extra = { id: "x", title: "T" };
            const kids = [<i key="1">one</i>, <i key="2">two</i>];
            return (
                <>
                    <p {...extra} title="A &amp; B" hidden>
                        Tom &amp; Jerry &lt;3
                        second line
                    </p>
                    <table><tbody><tr><ns.Row a="1" b="2" /></tr></tbody></table>
                    <b>{...kids}</b>
                    <em>{/* nothing */}</em>
                </>
            );
        }
        globalThis.App = App;
    "#;
    let mut e = Engine::new();
    let _dom = load_react(&mut e);
    e.eval_lang(tsx, SourceLang::Tsx).unwrap();
    let out = e
        .eval("ReactDOMServer.renderToStaticMarkup(React.createElement(globalThis.App))")
        .unwrap();
    assert_eq!(
        e.vm.to_string_lossy(&out),
        "<p id=\"x\" title=\"A &amp; B\" hidden=\"\">Tom &amp; Jerry &lt;3 second line</p>\
         <table><tbody><tr><td>1/2</td></tr></tbody></table>\
         <b><i>one</i><i>two</i></b><em></em>"
    );
}

#[test]
fn jsx_pragma_selects_the_factory() {
    use chidori_js::compiler::SourceLang;
    let jsx = r#"
        /** @jsx h */
        /** @jsxFrag Frag */
        const Frag = "frag";
        function h(tag, props, ...children) { return { tag, props, children }; }
        JSON.stringify(<a href="/x"><>hi</></a>);
    "#;
    let mut e = Engine::new();
    let out = e.eval_lang(jsx, SourceLang::Jsx).unwrap();
    assert_eq!(
        e.vm.to_string_lossy(&out),
        r#"{"tag":"a","props":{"href":"/x"},"children":[{"tag":"frag","props":null,"children":["hi"]}]}"#
    );
}
