//! Module admission for the TypeScript runtime: import policy, resolution,
//! and the engine configuration for running agent sources.
//!
//! There is NO transpile step. chidori executes TypeScript directly: the
//! engine (`chidori-js`) parses `.ts`/`.tsx` and lowers the TypeScript AST
//! straight to bytecode (see `chidori-js/src/compiler/ts.rs`). What the host
//! does before handing a source to the engine is purely *admission*:
//! [`prepare_module`] checks that the file parses (rendering rich
//! diagnostics when it does not) and that every import is allowed by the
//! run's [`TypeScriptImportPolicy`] and resolves. The source text itself is
//! passed through untouched, so every stack-frame position the engine
//! reports is already a position in the file the author wrote.

use std::path::{Path, PathBuf};

use anyhow::Result;
use chidori_js::compiler::{ModuleOptions, SourceLang};
use oxc::allocator::Allocator;
use oxc::parser::Parser;
use oxc::span::SourceType;

use crate::runtime::snapshot::TypeScriptImportPolicy;
use crate::runtime::typescript::resolver::{
    Resolution, ResolutionKind, Resolver, DEFAULT_CONDITIONS,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleImport {
    pub specifier: String,
    pub resolved_path: Option<PathBuf>,
    /// Kind of resolution, when the resolver was used. `None` for legacy
    /// `Relative`/`Project` paths where resolution shape isn't tracked.
    pub kind: Option<ResolutionKindTag>,
}

/// Plain-data mirror of `resolver::ResolutionKind` for callers that don't want
/// to depend on the resolver module directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionKindTag {
    Relative,
    Package { name: String, subpath: String },
    NodeBuiltin { name: String },
}

impl From<&ResolutionKind> for ResolutionKindTag {
    fn from(kind: &ResolutionKind) -> Self {
        match kind {
            ResolutionKind::Relative => ResolutionKindTag::Relative,
            ResolutionKind::Package { name, subpath } => ResolutionKindTag::Package {
                name: name.clone(),
                subpath: subpath.clone(),
            },
            ResolutionKind::NodeBuiltin { name } => {
                ResolutionKindTag::NodeBuiltin { name: name.clone() }
            }
        }
    }
}

/// Allowlist of `node:` builtins the resolver will accept under the `Node`
/// policy. Covers the full Node builtin module suite: shim sources live in
/// `runtime::typescript::builtins` (the original core set) and
/// `runtime::typescript::builtins_compat` (the rest — functional pure-JS
/// implementations plus fail-loud stubs for capabilities the runtime does not
/// grant).
pub const NODE_BUILTIN_ALLOWLIST: &[&str] = &[
    "process",
    "buffer",
    "util",
    "fs",
    "fs/promises",
    "crypto",
    "http",
    "https",
    "path",
    "path/posix",
    "events",
    "url",
    "assert",
    "assert/strict",
    "os",
    "async_hooks",
    "console",
    "constants",
    "diagnostics_channel",
    "domain",
    "module",
    "net",
    "path/win32",
    "perf_hooks",
    "punycode",
    "querystring",
    "stream",
    "stream/consumers",
    "stream/promises",
    "stream/web",
    "string_decoder",
    "sys",
    "test",
    "timers",
    "timers/promises",
    "tty",
    "util/types",
    "v8",
    "worker_threads",
    "child_process",
    "cluster",
    "dgram",
    "dns",
    "dns/promises",
    "http2",
    "inspector",
    "inspector/promises",
    "readline",
    "readline/promises",
    "repl",
    "tls",
    "trace_events",
    "vm",
    "wasi",
    "zlib",
];

/// Builtins Node only accepts with the `node:` prefix: they are excluded from
/// `module.builtinModules`, `isBuiltin("test")` is false, and a bare `test`
/// specifier resolves through node_modules, not to the shim.
pub const NODE_PREFIX_ONLY_BUILTINS: &[&str] = &["test"];

/// Walk up from `start` looking for a `package.json` and return the directory
/// that contains it. Falls back to `start`'s parent (or the cwd) if none
/// exists in the chain — this keeps single-file agent harnesses working.
pub fn find_workspace_root(start: &Path) -> PathBuf {
    let mut dir = start.parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        if current.join("package.json").is_file() {
            return current;
        }
        dir = current.parent().map(Path::to_path_buf);
    }
    start
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The source language of the module registered under `key`. File keys go
/// by extension; the engine's synthetic keys (`node:` builtin shims,
/// `vendor:` bundles) are plain JavaScript; and an agent file with no
/// recognized extension is TypeScript — agent sources always are.
pub fn module_lang(key: &str) -> SourceLang {
    if key.starts_with("node:") || key.starts_with("vendor:") {
        return SourceLang::Js;
    }
    SourceLang::from_label(key).unwrap_or(SourceLang::Ts)
}

/// The engine's compile options for agent modules. `chidori:agent` is the
/// host-injected SDK: it has no module at runtime, its bindings (`chidori`,
/// `run`, `defineTool`, …) are globals — so its imports are *ambient*.
pub fn engine_module_options() -> ModuleOptions {
    ModuleOptions {
        lang: None,
        ambient_modules: vec![CHIDORI_AGENT_SPECIFIER.to_string()],
    }
}

/// Configure a fresh engine to execute agent module graphs directly from
/// their TypeScript sources.
pub fn configure_engine(engine: &mut chidori_js::Engine) {
    engine.module_options = engine_module_options();
    engine.module_lang = Some(module_lang);
}

/// The parser dialect for `path` — the same language the engine will
/// compile it as.
fn source_type_for(path: &Path) -> SourceType {
    let lang = module_lang(&path.to_string_lossy());
    SourceType::default()
        .with_module(true)
        .with_typescript(lang.is_typescript())
        .with_jsx(lang.is_jsx())
}

/// Admit a module for execution: it must parse, and its imports must be
/// allowed by `import_policy` and resolve. Returns nothing — the engine runs
/// `source` itself, exactly as written.
///
/// Never cached: import validation consults the filesystem (relative import
/// resolution, package.json lookups), so its outcome can change between
/// calls with identical source.
pub fn prepare_module(
    path: &Path,
    source: &str,
    import_policy: TypeScriptImportPolicy,
) -> Result<()> {
    validate_imports_inner(path, source, import_policy, true, true)?;
    Ok(())
}

/// Render oxc diagnostics through miette's graphical report handler (the
/// diagnostic toolkit oxc's errors are built on): each error shows its
/// `file:line:column`, the offending source line, and a caret under the exact
/// span — instead of a bare message that leaves the user hunting for the
/// position. Unicode box-drawing, no ANSI color (output lands in error chains
/// and logs, not always a terminal).
fn render_diagnostics(
    path: &Path,
    source: &str,
    errors: &[oxc::diagnostics::OxcDiagnostic],
) -> String {
    use oxc::diagnostics::{GraphicalReportHandler, GraphicalTheme, NamedSource};
    let handler = GraphicalReportHandler::new_themed(GraphicalTheme::unicode_nocolor());
    let mut out = String::new();
    for err in errors {
        let report = err
            .clone()
            .with_source_code(NamedSource::new(path.to_string_lossy(), source.to_string()));
        if handler.render_report(&mut out, report.as_ref()).is_err() {
            // Rendering is best-effort presentation; never mask the error itself.
            out.push_str(&format!("\n{err}"));
        }
    }
    out
}

/// What one parse of a module source yields for admission.
struct SourceScan {
    /// Byte offset of the first dynamic `import(...)` expression.
    dynamic_import: Option<usize>,
    /// Every static module-graph edge; `None` when the source did not parse.
    specifiers: Option<Vec<CollectedSpecifier>>,
    /// Rendered parse diagnostics, when the source did not parse.
    parse_error: Option<String>,
}

/// Parse `source` once and collect its dynamic-import position and static
/// import/export specifiers from the AST — never a text scan: `import(` in a
/// comment, a string literal, or an identifier ending in "import" must not
/// count, and real dist files are minified (`import"node:module";var …`).
fn scan_source(path: &Path, source: &str) -> SourceScan {
    use oxc::ast::ast::{ImportExpression, Statement};
    use oxc::ast_visit::Visit;

    struct Finder {
        first: Option<usize>,
    }
    impl<'a> Visit<'a> for Finder {
        fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
            // Visitation is in source order, so the first hit is the earliest.
            if self.first.is_none() {
                self.first = Some(it.span.start as usize);
            }
        }
    }

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type_for(path)).parse();
    if !parsed.diagnostics.is_empty() {
        return SourceScan {
            dynamic_import: None,
            specifiers: None,
            parse_error: Some(render_diagnostics(path, source, &parsed.diagnostics)),
        };
    }
    let mut finder = Finder { first: None };
    finder.visit_program(&parsed.program);

    let mut out = Vec::new();
    let mut push = |start: usize, specifier: &str, type_only: bool| {
        let line_no = source[..start].bytes().filter(|&b| b == b'\n').count() + 1;
        out.push((line_no, specifier.to_string(), type_only));
    };
    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(d) => {
                push(
                    d.span.start as usize,
                    d.source.value.as_str(),
                    d.import_kind.is_type(),
                );
            }
            Statement::ExportAllDeclaration(d) => {
                push(
                    d.span.start as usize,
                    d.source.value.as_str(),
                    d.export_kind.is_type(),
                );
            }
            Statement::ExportNamedDeclaration(d) => {
                if let Some(src) = &d.source {
                    push(
                        d.span.start as usize,
                        src.value.as_str(),
                        d.export_kind.is_type(),
                    );
                }
            }
            _ => {}
        }
    }
    SourceScan {
        dynamic_import: finder.first,
        specifiers: Some(out),
        parse_error: None,
    }
}

#[cfg(test)]
pub fn validate_imports(
    path: &Path,
    source: &str,
    policy: TypeScriptImportPolicy,
) -> Result<Vec<ModuleImport>> {
    validate_imports_inner(path, source, policy, true, false)
}

/// Like [`validate_imports`], but tuned for describing the module graph of
/// THIRD-PARTY files (under `node_modules`): the dynamic-import rejection is
/// skipped there — a package's lazily-imported paths are not executed at link
/// time, and the runtime enforces the dynamic-import policy at the moment of
/// use — while every *static* edge still resolves strictly (an unresolvable
/// static edge fails the engine's eager loader the same way). Project files
/// keep the full policy.
pub fn module_graph_imports(
    path: &Path,
    source: &str,
    policy: TypeScriptImportPolicy,
) -> Result<Vec<ModuleImport>> {
    let third_party = path.components().any(|c| c.as_os_str() == "node_modules");
    validate_imports_inner(path, source, policy, !third_party, false)
}

fn validate_imports_inner(
    path: &Path,
    source: &str,
    policy: TypeScriptImportPolicy,
    reject_dynamic_import: bool,
    require_parse: bool,
) -> Result<Vec<ModuleImport>> {
    let mut imports = Vec::new();
    let project_root = path.parent().unwrap_or_else(|| Path::new("."));

    let scan = scan_source(path, source);
    // A source the engine is about to execute must parse; report it here,
    // with the offending line and a caret, before anything runs. (Graph
    // description of third-party files is lenient instead: it falls back to
    // a text scan below and lets the engine report the file if it is ever
    // actually loaded.)
    if let (true, Some(rendered)) = (require_parse, &scan.parse_error) {
        anyhow::bail!("{}: TypeScript parse error:{}", path.display(), rendered);
    }

    if let Some(span_start) = scan.dynamic_import.filter(|_| reject_dynamic_import) {
        let line_no = source[..span_start].bytes().filter(|&b| b == b'\n').count() + 1;
        anyhow::bail!(
            "{}:{}: dynamic import is disabled in durable TypeScript agents",
            path.display(),
            line_no
        );
    }
    let specifiers = scan
        .specifiers
        .unwrap_or_else(|| text_import_specifiers(source));

    // Lazily construct the Node resolver only when needed — it touches the
    // filesystem to read package.json files, which we don't want under the
    // legacy policies.
    let mut node_resolver: Option<Resolver> = None;

    for (line_no, specifier, type_only) in specifiers {
        if is_chidori_sdk_specifier(&specifier) {
            imports.push(ModuleImport {
                specifier,
                resolved_path: None,
                kind: None,
            });
            continue;
        }

        if is_legacy_chidori_specifier(&specifier) {
            anyhow::bail!(
                "{}:{}: importing the agent SDK from \"{}\" is no longer supported. \
                 Import from \"{}\" instead — the bare `chidori` npm name belongs to \
                 an unrelated package, so the SDK now uses an un-installable virtual \
                 specifier. (For editor types: `npm install -D @1kbirds/chidori` and \
                 add `/// <reference types=\"@1kbirds/chidori/agent-env\" />`.)",
                path.display(),
                line_no,
                specifier,
                CHIDORI_AGENT_SPECIFIER,
            );
        }

        // Type-only imports/exports are erased by the compiler: no runtime
        // edge, nothing to resolve (a types-only package need not exist on
        // disk). The name checks above still apply.
        if type_only {
            continue;
        }

        // Vendored packages (react, react-dom/server, …) are served from the
        // built-in registry, not the filesystem — accept them under any policy.
        if crate::runtime::typescript::builtins::is_vendored_package(&specifier) {
            imports.push(ModuleImport {
                specifier,
                resolved_path: None,
                kind: None,
            });
            continue;
        }

        match policy {
            TypeScriptImportPolicy::None => {
                anyhow::bail!(
                    "{}:{}: local TypeScript imports are disabled: {}",
                    path.display(),
                    line_no,
                    specifier
                );
            }
            TypeScriptImportPolicy::Relative => {
                if !is_relative_import(&specifier) {
                    anyhow::bail!(
                        "{}:{}: bare TypeScript imports are disabled: {}",
                        path.display(),
                        line_no,
                        specifier
                    );
                }
                let resolved =
                    resolve_relative_import(path, project_root, project_root, &specifier, line_no)?;
                imports.push(ModuleImport {
                    specifier,
                    resolved_path: Some(resolved),
                    kind: None,
                });
            }
            TypeScriptImportPolicy::Project => {
                if is_relative_import(&specifier) {
                    let resolved = resolve_relative_import(
                        path,
                        project_root,
                        project_root,
                        &specifier,
                        line_no,
                    )?;
                    imports.push(ModuleImport {
                        specifier,
                        resolved_path: Some(resolved),
                        kind: None,
                    });
                } else {
                    imports.push(ModuleImport {
                        specifier,
                        resolved_path: None,
                        kind: None,
                    });
                }
            }
            TypeScriptImportPolicy::Node => {
                let resolver = node_resolver.get_or_insert_with(|| {
                    let root = find_workspace_root(path);
                    Resolver::new(
                        root,
                        DEFAULT_CONDITIONS.iter().copied(),
                        NODE_BUILTIN_ALLOWLIST.iter().copied(),
                    )
                });
                let Resolution {
                    kind,
                    resolved_path,
                } = resolver.resolve(&specifier, path).map_err(|err| {
                    anyhow::anyhow!(
                        "{}:{}: cannot resolve `{}`: {}",
                        path.display(),
                        line_no,
                        specifier,
                        err
                    )
                })?;
                imports.push(ModuleImport {
                    specifier,
                    resolved_path: Some(resolved_path),
                    kind: Some(ResolutionKindTag::from(&kind)),
                });
            }
        }
    }

    Ok(imports)
}

/// One collected specifier: (line, specifier, type_only). Type-only imports
/// are erased by the compiler — they get the name checks (legacy-SDK
/// migration, policy) but never resolve to a module-graph edge.
type CollectedSpecifier = (usize, String, bool);

/// Line-oriented fallback for sources oxc cannot parse (graph description
/// only — see `validate_imports_inner`).
fn text_import_specifiers(source: &str) -> Vec<CollectedSpecifier> {
    let mut out = Vec::new();
    for (line_no, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("import ") {
            if let Some(specifier) =
                specifier_after_from(trimmed).or_else(|| side_effect_import(trimmed))
            {
                out.push((line_no + 1, specifier, false));
            }
        } else if trimmed.starts_with("export ") {
            if let Some(specifier) = specifier_after_from(trimmed) {
                out.push((line_no + 1, specifier, false));
            }
        }
    }
    out
}

/// The virtual SDK module has no on-disk form at runtime; the host injects its
/// exports. Agents may import it by the bare historical name or by the
/// published npm package name.
/// The virtual module specifier that marks the host-injected agent SDK
/// (`Chidori`, `ToolDefinition`, the `chidori`/`run` globals, …). It is
/// deliberately a URL-style scheme — like `node:fs` or `bun:test` — that can
/// never be an installable npm package, so there is no third-party package to
/// confuse it with. The engine treats this import as ambient (see
/// [`engine_module_options`]) and the host supplies the values as globals.
pub(crate) const CHIDORI_AGENT_SPECIFIER: &str = "chidori:agent";

/// Specifiers that used to mark the injected SDK. The bare `chidori` name
/// belongs to an unrelated npm package — a dependency-confusion hazard, since an
/// author (or an LLM generating agent code) who tried to `npm install chidori`
/// for editor types would pull a package we don't control. Agent files must now
/// import from `chidori:agent`; we still recognize the old spellings so we can
/// emit a clear migration error rather than an opaque resolution failure.
const LEGACY_CHIDORI_SPECIFIERS: &[&str] = &["chidori", "@1kbirds/chidori"];

fn is_chidori_sdk_specifier(specifier: &str) -> bool {
    specifier == CHIDORI_AGENT_SPECIFIER
}

fn is_legacy_chidori_specifier(specifier: &str) -> bool {
    LEGACY_CHIDORI_SPECIFIERS.contains(&specifier)
}

fn specifier_after_from(line: &str) -> Option<String> {
    let from_index = line.find(" from ")?;
    quoted_specifier(&line[from_index + 6..])
}

fn side_effect_import(line: &str) -> Option<String> {
    let rest = line.strip_prefix("import ")?;
    quoted_specifier(rest)
}

fn quoted_specifier(input: &str) -> Option<String> {
    let input = input.trim_start();
    let quote = input.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let end = input[1..].find(quote)?;
    Some(input[1..1 + end].to_string())
}

fn is_relative_import(specifier: &str) -> bool {
    specifier.starts_with("./") || specifier.starts_with("../")
}

/// Resolve a relative import: joined onto `base_dir` (the importer's
/// directory), contained within `containment_root` — the workspace root on
/// the runtime path, so `../shared/util` between project files works while
/// escaping the project still fails.
pub(crate) fn resolve_relative_import(
    source_path: &Path,
    base_dir: &Path,
    containment_root: &Path,
    specifier: &str,
    line_no: usize,
) -> Result<PathBuf> {
    let path = base_dir.join(specifier);
    let normalized = normalize_path(&path);
    let root = normalize_path(containment_root);
    if !normalized.starts_with(&root) {
        anyhow::bail!(
            "{}:{}: TypeScript import escapes project root: {}",
            source_path.display(),
            line_no,
            specifier
        );
    }
    // Bundler-style extension probing. ts-node, Bun, Deno, and the TS Bundler
    // resolver all let `import "./tools/x"` resolve to `./tools/x.ts`; agents
    // should not have to know our module loader is stricter. If the specifier
    // already names a file (with or without a known extension), use it as-is.
    // Otherwise probe `.ts`/`.tsx`/`.js`/`.mjs`/`.cjs` and return the first
    // that exists, then a directory's `index.*` (matching the Node resolver's
    // `load_as_file` → `load_as_index` order, so `chidori check` and the
    // runtime agree on `import "./dir"`). If none exist, default to the `.ts`
    // candidate so a missing-file error names the most likely intended path.
    if normalized.is_file() {
        return Ok(normalized);
    }
    let known_extensions = ["ts", "tsx", "js", "mjs", "cjs", "json"];
    let has_known_ext = Path::new(specifier)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| known_extensions.contains(&ext))
        .unwrap_or(false);
    if has_known_ext {
        return Ok(normalized);
    }
    for ext in ["ts", "tsx", "js", "mjs", "cjs"] {
        let mut candidate = normalized.clone().into_os_string();
        candidate.push(".");
        candidate.push(ext);
        let candidate = PathBuf::from(candidate);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if normalized.is_dir() {
        for ext in ["ts", "tsx", "js", "mjs", "cjs"] {
            let candidate = normalized.join(format!("index.{ext}"));
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let mut fallback = normalized.into_os_string();
    fallback.push(".ts");
    Ok(PathBuf::from(fallback))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::snapshot::TypeScriptImportPolicy;

    /// Compile `source` the way a run does: admission, then the engine's own
    /// TypeScript compiler — no intermediate JavaScript exists to inspect.
    fn compile_direct(path: &str, source: &str) -> chidori_js::module::CompiledModule {
        prepare_module(Path::new(path), source, TypeScriptImportPolicy::Relative)
            .unwrap_or_else(|e| panic!("{path} not admitted: {e:#}"));
        let mut options = engine_module_options();
        options.lang = Some(module_lang(path));
        chidori_js::compiler::compile_module_with(source, Some(path), &options)
            .unwrap_or_else(|e| panic!("{path} does not compile directly: {e}"))
    }

    #[test]
    fn dynamic_import_expression_is_rejected_with_its_line() {
        let source = "const x = 1;\nconst mod = await import(\"./other.ts\");\n";
        let err = validate_imports(
            Path::new("/tmp/project/agent.ts"),
            source,
            TypeScriptImportPolicy::Relative,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("dynamic import is disabled"), "{msg}");
        assert!(msg.contains("agent.ts:2"), "line should be 2: {msg}");
    }

    #[test]
    fn import_in_comment_string_or_identifier_is_not_dynamic_import() {
        let source = r#"
            // A comment mentioning import( must not fail the file.
            const s = "also fine in a string: import(x)";
            function reimport(v: string) { return v; }
            const t = reimport(s);
            export async function agent() { return { t }; }
        "#;
        let imports = validate_imports(
            Path::new("/tmp/project/agent.ts"),
            source,
            TypeScriptImportPolicy::Relative,
        )
        .unwrap();
        assert!(imports.is_empty());
    }

    #[test]
    fn unparseable_source_is_lenient_for_graph_description_but_rejected_for_execution() {
        let source = "const value = { a: 1, b: 2 ;\n";
        let path = Path::new("/tmp/project/agent.ts");
        // Describing a graph: a parse error is not misreported as an import
        // problem (the text-scan fallback finds no edges).
        assert!(validate_imports(path, source, TypeScriptImportPolicy::Relative).is_ok());
        // Admitting a module for execution: it must parse, and the error
        // shows where.
        let err = prepare_module(path, source, TypeScriptImportPolicy::Relative)
            .unwrap_err()
            .to_string();
        assert!(err.contains("TypeScript parse error"), "{err}");
        assert!(err.contains("agent.ts:1:"), "position is rendered: {err}");
    }

    /// Agent-authoring TypeScript the old strip-types pipeline was tested
    /// against, now compiled DIRECTLY by the engine: every sample must
    /// compile from its TypeScript source, and none may request a module
    /// (their only imports are the ambient `chidori:agent` SDK).
    #[test]
    fn agent_typescript_compiles_directly_without_a_transpile_step() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "basic_type_syntax",
                "/tmp/project/agent.ts",
                r#"
            import type { Chidori } from "chidori:agent";
            type Input = { name: string };
            export async function agent(input: Input, chidori: Chidori): Promise<object> {
                const greeting: string = input.name;
                return { greeting };
            }
        "#,
            ),
            (
                "multiline_function_parameter_types",
                "/tmp/project/agent.ts",
                r#"
            import type { Chidori } from "chidori:agent";
            export async function agent(
                input: { name?: string },
                chidori: Chidori,
            ) {
                const name = input.name ?? "world";
                return { greeting: name };
            }
        "#,
            ),
            (
                "multiline_type_and_interface_declarations",
                "/tmp/project/agent.ts",
                r#"
            import type { Chidori } from "chidori:agent";
            export interface Input {
                topic: string;
                limit?: number;
            }
            export type Result =
                | { ok: true; topic: string }
                | { ok: false; error: string };
            export async function agent(input: Input, chidori: Chidori): Promise<Result> {
                await chidori.log("topic", { topic: input.topic });
                return { ok: true, topic: input.topic };
            }
        "#,
            ),
            (
                "arrow_function_parameter_types",
                "/tmp/project/agent.ts",
                r#"
            export async function agent(input, chidori) {
                const top5 = [];
                const pages = await chidori.parallel(
                    top5.map((result: { url: string; title: string }) => async () => {
                        return { url: result.url, title: result.title };
                    })
                );
                const links = pages.map(
                    (p: { url: string; title: string }, i: number) => ({
                        label: `${i}: ${p.title}`,
                        url: p.url,
                    })
                );
                return { links };
            }
        "#,
            ),
            (
                "arrow_function_return_types_and_predicates",
                "/tmp/project/agent.ts",
                r#"
            export async function agent(input, chidori) {
                const titles = [1, null, 2]
                    .map((x) => (typeof x === "number" ? String(x) : null))
                    .filter((t): t is string => t !== null);
                const double = (n: number): number => n * 2;
                const obj = (k): { v: number } => ({ v: 1 });
                return { titles, doubled: double(3), obj: obj("a") };
            }
        "#,
            ),
            (
                "line_comments_so_collapse_does_not_swallow_code",
                "/tmp/project/agent.ts",
                r#"
            export async function agent(input, chidori) {
                const before = 1; // a trailing comment
                // a full-line comment
                const after = 2;
                return { before, after };
            }
        "#,
            ),
            (
                "object_literal_values",
                "/tmp/project/tools/web_search.ts",
                r#"
            import { Chidori, ToolDefinition } from "chidori:agent";

            export const tool: ToolDefinition = {
                name: "web_search",
                parameters: { type: "object" },
            };
            export async function agent(input, chidori) {
                return { now: Date.now(), iso: new Date().toISOString() };
            }
        "#,
            ),
            (
                "satisfies_and_as_const_assertions",
                "/tmp/project/tools/web_search.ts",
                r#"
            import { ToolDefinition } from "chidori:agent";

            const prompt = "Only call chidori.tool(name, args) directly for deterministic work when the exact args are already known and the tool is either implemented by this project or explicitly described by the user as an available runtime tool. ";
            const template = `Do not strip as const or satisfies ToolDefinition inside templates`;
            export const tool = {
                name: "web_search",
                description: "Search",
                parameters: {
                    type: "object",
                    required: ["query"] as const,
                },
            } as const satisfies ToolDefinition;

            const fallback = { ok: true } as { ok: boolean };
        "#,
            ),
            (
                "return_type_with_object_literal",
                "/tmp/project/tools/read_url.ts",
                r#"
            import { Chidori } from "chidori:agent";

            export async function run(
                args: { url: string },
                chidori: Chidori,
            ): Promise<{ url: string; content: string }> {
                return { url: args.url, content: "ok" };
            }

            export async function inline(args: { url: string }, chidori: Chidori): { url: string; content: string } {
                return { url: args.url, content: "ok" };
            }
        "#,
            ),
            (
                "multiline_as_type_assertion_and_catch_annotation",
                "/tmp/project/tools/web_search.ts",
                r#"
            export async function run(args, chidori) {
                const response = await fetch("https://example.test");
                let content: string;
                const data = response.body as {
                    web?: {
                        results?: Array<{
                            title: string;
                            url: string;
                        }>
                    }
                };
                try {
                    return { count: data?.web?.results?.length ?? 0 };
                } catch (error: any) {
                    return { error: error?.message ?? "failed" };
                }
            }
        "#,
            ),
            (
                "colons_inside_initializers",
                "/tmp/project/tools/web_search.ts",
                r#"
            export async function run(args, chidori) {
                const response = await fetch("https://api.search.brave.com/res/v1/web/search", {
                    method: "GET",
                });
                const message = args.ok ? "ok" : String(args.error);
                return { response, message };
            }
        "#,
            ),
        ];
        for (name, path, source) in cases {
            let compiled = compile_direct(path, source);
            assert!(
                compiled.requested.is_empty(),
                "{name}: the SDK import is ambient, nothing is requested: {:?}",
                compiled.requested
            );
        }
    }

    #[test]
    fn sdk_value_imports_are_ambient_and_other_imports_are_requested() {
        let source = r#"
            import { chidori, run, type Chidori } from "chidori:agent";
            import type { OnlyAType } from "./types.ts";
            import { helper } from "./helper.ts";

            run(async (input: OnlyAType) => {
                await chidori.log("hi");
                return { ok: helper(input) };
            });
        "#;
        let mut options = engine_module_options();
        options.lang = Some(SourceLang::Ts);
        let compiled =
            chidori_js::compiler::compile_module_with(source, Some("inline.ts"), &options).unwrap();
        // `chidori:agent` has no module; `./types.ts` is type-only.
        assert_eq!(compiled.requested, ["./helper.ts"]);
        assert_eq!(compiled.imports.len(), 1);
    }

    #[test]
    fn module_language_follows_the_key() {
        assert_eq!(module_lang("/p/agent.ts"), SourceLang::Ts);
        assert_eq!(module_lang("/p/view.tsx"), SourceLang::Tsx);
        assert_eq!(module_lang("/p/node_modules/x/index.mjs"), SourceLang::Js);
        assert_eq!(module_lang("/p/data.json"), SourceLang::Js);
        assert_eq!(module_lang("node:fs"), SourceLang::Js);
        assert_eq!(module_lang("vendor:react"), SourceLang::Js);
        // Agent sources with no (or an unknown) extension are TypeScript.
        assert_eq!(module_lang("/p/agent"), SourceLang::Ts);
    }

    #[test]
    fn legacy_chidori_specifiers_are_rejected_with_migration_error() {
        // The bare `chidori` name and the `@1kbirds/chidori` scope used to mark
        // the injected SDK. Both are now rejected in favor of `chidori:agent`,
        // with an error that names the new specifier.
        for legacy in ["chidori", "@1kbirds/chidori"] {
            let source = format!(
                "import type {{ Chidori }} from \"{legacy}\";\n\
                 export async function agent(input, chidori: Chidori) {{ return {{ ok: true }}; }}\n"
            );

            let err = prepare_module(
                Path::new("/tmp/project/agents/legacy.ts"),
                &source,
                TypeScriptImportPolicy::Relative,
            )
            .unwrap_err()
            .to_string();

            assert!(
                err.contains("chidori:agent"),
                "error should point at the new specifier, got: {err}"
            );
            assert!(
                err.contains(legacy),
                "error should name the legacy specifier {legacy}, got: {err}"
            );
        }
    }

    #[test]
    fn relative_import_policy_rejects_bare_imports() {
        let source = r#"import { x } from "left-pad";"#;
        let err = validate_imports(
            Path::new("/tmp/project/agent.ts"),
            source,
            TypeScriptImportPolicy::Relative,
        )
        .unwrap_err();
        assert!(err.to_string().contains("bare TypeScript imports"));
    }

    #[test]
    fn none_import_policy_rejects_relative_imports() {
        let source = r#"import { x } from "./x.ts";"#;
        let err = validate_imports(
            Path::new("/tmp/project/agent.ts"),
            source,
            TypeScriptImportPolicy::None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("disabled"));
        assert!(err.to_string().contains(":1:"));
    }

    #[test]
    fn dynamic_imports_are_rejected() {
        let source = r#"const x = await import("./x.ts");"#;
        let err = validate_imports(
            Path::new("/tmp/project/agent.ts"),
            source,
            TypeScriptImportPolicy::Project,
        )
        .unwrap_err();
        assert!(err.to_string().contains("dynamic import"));
        assert!(err.to_string().contains(":1:"));
    }

    /// Admission is never cached: the same `(path, source)` is re-validated
    /// against whatever policy each call carries.
    #[test]
    fn admission_always_revalidates_import_policy() {
        let source = r#"
            import { helper } from "./helper.ts";
            export async function agent() { return helper(); }
        "#;
        let dir = std::env::temp_dir().join(format!("chidori-admit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("helper.ts"), "export const helper = () => 1;").unwrap();
        let path = dir.join("agent.ts");
        prepare_module(&path, source, TypeScriptImportPolicy::Relative).unwrap();
        let err = prepare_module(&path, source, TypeScriptImportPolicy::None).unwrap_err();
        assert!(err.to_string().contains("imports are disabled"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
