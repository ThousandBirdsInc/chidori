//! Assembling a browser-authored agent into a durable *bundle*.
//!
//! There is no TypeScript→JavaScript step here: the engine's compiler lowers
//! the TypeScript (and JSX) syntax tree straight to bytecode. A bundle is
//! therefore the author's source verbatim, behind the host prelude and a
//! one-line language pragma (`// @chidori-lang ts ambient=chidori:agent`)
//! that tells the replay runtime how to read it. Because the pragma is part
//! of the bundle text, the saved `DurableBlob` stays self-describing and its
//! format is unchanged; bundles without a pragma remain plain JavaScript.

use chidori_js::compiler::{self, ScriptOptions, SourceLang};

/// The module whose imports name host-injected globals (the `chidori` API
/// object the prelude installs) rather than a real module.
const SDK_MODULE: &str = "chidori:agent";

/// Build the bundle for `source`: language pragma + `prelude` + the source,
/// unmodified. `filename` picks the dialect (`.tsx`/`.jsx` enable JSX);
/// anything unrecognized is treated as `.ts`. The bundle is compiled once
/// here, so syntax errors surface now rather than at first run (and the
/// runtime's compile of the same text is then a cache hit).
pub fn agent_bundle(prelude: &str, source: &str, filename: &str) -> Result<String, String> {
    let options = ScriptOptions {
        lang: SourceLang::from_label(filename).unwrap_or(SourceLang::Ts),
        module_syntax: true,
        ambient_modules: vec![SDK_MODULE.to_string()],
    };
    let mut bundle = options.bundle_header();
    bundle.push_str(prelude);
    if !prelude.is_empty() && !prelude.ends_with('\n') {
        bundle.push('\n');
    }
    bundle.push_str(source);
    compiler::compile_bundle_cached(&bundle).map_err(|e| format!("{filename}: {e}"))?;
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::agent_bundle;

    #[test]
    fn the_bundle_is_the_source_verbatim_behind_a_pragma() {
        let ts = "interface G { text: string }\nconst g = { text: 'hi' } satisfies G;\n";
        let bundle = agent_bundle("globalThis.chidori = {};\n", ts, "agent.ts").unwrap();
        assert!(bundle.starts_with("// @chidori-lang ts ambient=chidori:agent\n"));
        assert!(bundle.ends_with(ts), "TypeScript is carried, not rewritten");
    }

    #[test]
    fn sdk_imports_and_tsx_are_accepted() {
        let tsx = "import { chidori, type Chidori } from \"chidori:agent\";\n\
                   const React = { createElement: (...a: unknown[]) => a };\n\
                   const el = <div id=\"x\">{chidori.tag}</div>;\n";
        let bundle = agent_bundle("globalThis.chidori = { tag: 1 };", tsx, "agent.tsx").unwrap();
        assert!(bundle.starts_with("// @chidori-lang tsx "));
    }

    #[test]
    fn syntax_errors_are_reported_with_the_filename() {
        let err = agent_bundle("", "const = ;", "agent.ts").unwrap_err();
        assert!(err.starts_with("agent.ts: "), "got: {err}");
    }

    #[test]
    fn javascript_sources_stay_javascript() {
        assert!(agent_bundle("", "const x: number = 1;", "agent.js").is_err());
        let bundle = agent_bundle("", "const x = 1;", "agent.js").unwrap();
        assert!(bundle.starts_with("// @chidori-lang js "));
    }
}
