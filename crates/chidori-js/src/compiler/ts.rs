//! Native TypeScript lowering.
//!
//! chidori executes TypeScript **directly**: the parser produces a TypeScript
//! AST and the bytecode compiler consumes it as-is. Nothing here rewrites the
//! tree or prints JavaScript — each TypeScript construct is either *skipped*
//! (it has no runtime meaning) or *compiled straight to bytecode*:
//!
//! | construct                                   | handling                         |
//! |---------------------------------------------|----------------------------------|
//! | type annotations, generics, `as`/`satisfies`/`!` | skipped (never visited)     |
//! | `interface`, `type`, `declare …`, overloads | [`ambient_stmt`] — no code       |
//! | `import type`, type-only/unused-as-value imports | [`analyze`] — no request, no binding |
//! | `export type`, `export { SomeType }`        | [`analyze`] — no export entry    |
//! | `enum`                                      | [`Compiler::compile_ts_enum`]    |
//! | `namespace` / `module`                      | [`Compiler::compile_ts_namespace`] |
//! | `import A = B.C`                            | [`Compiler::compile_ts_import_equals`] |
//! | constructor parameter properties            | [`parameter_properties`]         |
//! | abstract / `declare` class members          | [`erased_field`], body-less methods |
//!
//! Semantics follow `isolatedModules` TypeScript (each file stands alone),
//! which is also what every single-file TS toolchain implements.

use std::collections::HashSet;

use oxc::ast::ast::*;
use oxc::semantic::{Scoping, SymbolFlags};

use super::{jsx::JsxPragmas, Compiler, SourceLang, R};
use crate::bytecode::Op;

/// Import/export elision facts for one TypeScript source, computed once from
/// the semantic pass and consulted while compiling. Keys are the `span.start`
/// of the node in question (unique within a file).
#[derive(Default)]
pub(super) struct TsInfo {
    /// Import bindings (`import { T }`, `import D`, `import * as N`,
    /// `import A = B.C`) that are never referenced as a VALUE: they declare
    /// no runtime binding.
    elided_bindings: HashSet<u32>,
    /// `export { T }` specifiers / `export default T` identifiers that name
    /// a type.
    elided_exports: HashSet<u32>,
}

/// Does `symbol` have any value-position use? Mirrors TypeScript's import
/// elision rule: an import is kept only when something reads it as a value.
fn has_value_reference(scoping: &Scoping, id: &BindingIdentifier, jsx: &JsxPragmas) -> bool {
    let symbol_id = id.symbol_id();
    // `import T from 'm'; const T = 1;` — a value redeclaration shadows the
    // import, which is therefore dead.
    if (scoping.symbol_flags(symbol_id) - SymbolFlags::Import).is_value() {
        return false;
    }
    if scoping
        .get_resolved_references(symbol_id)
        .any(|reference| !reference.is_type())
    {
        return true;
    }
    // The JSX factory root (`React`) is referenced implicitly by every
    // element.
    jsx.uses_binding(id.name.as_str())
}

fn refers_to_type(scoping: &Scoping, ident: &IdentifierReference) -> bool {
    let reference = scoping.get_reference(ident.reference_id());
    reference.symbol_id().is_some_and(|symbol_id| {
        reference.is_type()
            || scoping.symbol_flags(symbol_id).is_ambient()
                && scoping
                    .symbol_redeclarations(symbol_id)
                    .iter()
                    .all(|r| r.flags.is_ambient())
    })
}

/// Compute the elision facts for `program`. JavaScript sources get the empty
/// set: in JS every import is linked whether or not it is used.
pub(super) fn analyze(
    program: &Program,
    scoping: &Scoping,
    lang: SourceLang,
    jsx: &JsxPragmas,
) -> TsInfo {
    let mut info = TsInfo::default();
    if !lang.is_typescript() {
        return info;
    }
    fn walk(stmts: &[Statement], scoping: &Scoping, jsx: &JsxPragmas, info: &mut TsInfo) {
        for stmt in stmts {
            match stmt {
                Statement::ImportDeclaration(d) => {
                    for spec in d.specifiers.iter().flatten() {
                        let local = match spec {
                            ImportDeclarationSpecifier::ImportSpecifier(s) => &s.local,
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => &s.local,
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => &s.local,
                        };
                        if !has_value_reference(scoping, local, jsx) {
                            info.elided_bindings.insert(local.span.start);
                        }
                    }
                }
                Statement::TSImportEqualsDeclaration(d) => {
                    if !has_value_reference(scoping, &d.id, jsx) {
                        info.elided_bindings.insert(d.id.span.start);
                    }
                }
                Statement::ExportNamedDeclaration(d) => {
                    match &d.declaration {
                        // `export import A = B.C` is always kept: it IS an
                        // export of the value.
                        Some(Declaration::TSModuleDeclaration(m)) => {
                            if let Some(body) = module_block(m) {
                                walk(body, scoping, jsx, info);
                            }
                        }
                        Some(_) => {}
                        None if d.source.is_none() => {
                            for spec in &d.specifiers {
                                if let ModuleExportName::IdentifierReference(ident) = &spec.local {
                                    if refers_to_type(scoping, ident) {
                                        info.elided_exports.insert(spec.span.start);
                                    }
                                }
                            }
                        }
                        None => {}
                    }
                }
                Statement::ExportDefaultDeclaration(d) => {
                    if let ExportDefaultDeclarationKind::Identifier(ident) = &d.declaration {
                        if refers_to_type(scoping, ident) {
                            info.elided_exports.insert(d.span.start);
                        }
                    }
                }
                Statement::TSModuleDeclaration(m) => {
                    if let Some(body) = module_block(m) {
                        walk(body, scoping, jsx, info);
                    }
                }
                _ => {}
            }
        }
    }
    walk(&program.body, scoping, jsx, &mut info);
    info
}

/// The innermost statement block of a namespace declaration (`namespace
/// A.B.C { … }` nests declarations; the block belongs to `C`).
fn module_block<'a, 'b>(m: &'b TSModuleDeclaration<'a>) -> Option<&'b [Statement<'a>]> {
    match m.body.as_ref()? {
        TSModuleDeclarationBody::TSModuleDeclaration(inner) => module_block(inner),
        TSModuleDeclarationBody::TSModuleBlock(b) => Some(&b.body),
    }
}

/// The body statements of an instantiated namespace statement (looking
/// through `export namespace`), for hoisting passes that must descend into
/// it. `None` for every other statement.
pub(super) fn namespace_block<'a, 'b>(stmt: &'b Statement<'a>) -> Option<&'b [Statement<'a>]> {
    let m = match stmt {
        Statement::TSModuleDeclaration(m) => m,
        Statement::ExportNamedDeclaration(e) => match e.declaration.as_ref()? {
            Declaration::TSModuleDeclaration(m) => m,
            _ => return None,
        },
        _ => return None,
    };
    module_block(m)
}

/// Does a namespace produce a runtime object? A namespace holding only types
/// (or nothing) is *non-instantiated*: TypeScript emits no code for it.
fn namespace_instantiated(m: &TSModuleDeclaration) -> bool {
    if m.declare || !matches!(m.id, TSModuleDeclarationName::Identifier(_)) {
        return false;
    }
    match &m.body {
        None => false,
        Some(TSModuleDeclarationBody::TSModuleDeclaration(inner)) => namespace_instantiated(inner),
        Some(TSModuleDeclarationBody::TSModuleBlock(b)) => b.body.iter().any(|s| !ambient_stmt(s)),
    }
}

fn ambient_decl(decl: &Declaration) -> bool {
    match decl {
        Declaration::VariableDeclaration(d) => d.declare,
        Declaration::FunctionDeclaration(f) => f.declare || f.body.is_none(),
        Declaration::ClassDeclaration(c) => c.declare,
        Declaration::TSTypeAliasDeclaration(_) | Declaration::TSInterfaceDeclaration(_) => true,
        Declaration::TSEnumDeclaration(e) => e.declare,
        Declaration::TSModuleDeclaration(m) => !namespace_instantiated(m),
        Declaration::TSGlobalDeclaration(_) => true,
        Declaration::TSImportEqualsDeclaration(i) => i.import_kind.is_type(),
    }
}

/// A statement with NO runtime meaning, decidable from syntax alone: type
/// declarations, `declare` forms, overload signatures, `import type` /
/// `export type`, and non-instantiated namespaces. Hoisting passes and
/// `compile_stmt` skip these outright. (Never true for JavaScript sources —
/// none of these forms parse there.)
pub(super) fn ambient_stmt(stmt: &Statement) -> bool {
    match stmt {
        Statement::VariableDeclaration(d) => d.declare,
        Statement::FunctionDeclaration(f) => f.declare || f.body.is_none(),
        Statement::ClassDeclaration(c) => c.declare,
        Statement::TSTypeAliasDeclaration(_)
        | Statement::TSInterfaceDeclaration(_)
        | Statement::TSGlobalDeclaration(_)
        | Statement::TSNamespaceExportDeclaration(_) => true,
        Statement::TSEnumDeclaration(e) => e.declare,
        Statement::TSModuleDeclaration(m) => !namespace_instantiated(m),
        Statement::TSImportEqualsDeclaration(i) => i.import_kind.is_type(),
        Statement::ImportDeclaration(d) => d.import_kind.is_type(),
        Statement::ExportAllDeclaration(d) => d.export_kind.is_type(),
        Statement::ExportNamedDeclaration(d) => {
            d.export_kind.is_type() || d.declaration.as_ref().is_some_and(ambient_decl)
        }
        Statement::ExportDefaultDeclaration(d) => match &d.declaration {
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => true,
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.body.is_none(),
            ExportDefaultDeclarationKind::ClassDeclaration(c) => c.declare,
            _ => false,
        },
        _ => false,
    }
}

/// A script-level function declaration that actually declares a function
/// (i.e. not an overload signature / `declare function`).
pub(super) fn script_function_decl<'a>(stmt: &'a Statement) -> Option<&'a Function<'a>> {
    // (`export function f` reaches a script only in module-syntax bundles,
    // where the `export` modifier is inert.)
    super::stmt_function_decl(stmt).filter(|f| !f.declare)
}

/// A class field that defines nothing at runtime: `declare x: T` and
/// `abstract x: T`.
pub(super) fn erased_field(p: &PropertyDefinition) -> bool {
    p.declare
        || matches!(
            p.r#type,
            PropertyDefinitionType::TSAbstractPropertyDefinition
        )
}

/// The names of a constructor's parameter properties — parameters carrying
/// an accessibility modifier, `readonly`, or `override` — in declaration
/// order. Each becomes `this.<name> = <name>` once `this` is bound.
pub(super) fn parameter_properties(params: &FormalParameters) -> Vec<String> {
    params
        .items
        .iter()
        .filter(|p| p.accessibility.is_some() || p.readonly || p.r#override)
        .filter_map(|p| match &p.pattern {
            BindingPattern::BindingIdentifier(id) => Some(id.name.as_str().to_string()),
            _ => None,
        })
        .collect()
}

/// What is statically known about an enum member's value. Drives the two
/// decisions TypeScript makes at compile time: auto-increment (`B` after
/// `A = 5` is `6`) and whether a member gets a reverse mapping (numeric and
/// computed members do; string members do not).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum EnumConst {
    Num(f64),
    Str,
    /// Computed at runtime; TypeScript treats it as numeric.
    Unknown,
}

fn js_to_int32(n: f64) -> i32 {
    if !n.is_finite() {
        return 0;
    }
    let m = n.trunc().rem_euclid(4294967296.0);
    (m as u64 as u32) as i32
}

type EnumTable = std::collections::HashMap<String, Vec<(String, EnumConst)>>;

fn lookup_member(members: &[(String, EnumConst)], name: &str) -> Option<EnumConst> {
    members
        .iter()
        .rev()
        .find(|(n, _)| n == name)
        .map(|(_, v)| *v)
}

/// Constant-fold an enum initializer as far as TypeScript does.
fn eval_enum_const(
    e: &Expression,
    this_enum: &str,
    members: &[(String, EnumConst)],
    all: &EnumTable,
) -> EnumConst {
    use oxc::syntax::operator::{BinaryOperator as B, UnaryOperator as U};
    let rec = |e: &Expression| eval_enum_const(e, this_enum, members, all);
    let member_of = |enum_name: &str, member: &str| -> EnumConst {
        if enum_name == this_enum {
            lookup_member(members, member).unwrap_or(EnumConst::Unknown)
        } else {
            all.get(enum_name)
                .and_then(|m| lookup_member(m, member))
                .unwrap_or(EnumConst::Unknown)
        }
    };
    match e {
        Expression::NumericLiteral(n) => EnumConst::Num(n.value),
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => EnumConst::Str,
        Expression::ParenthesizedExpression(p) => rec(&p.expression),
        Expression::TSAsExpression(t) => rec(&t.expression),
        Expression::TSSatisfiesExpression(t) => rec(&t.expression),
        Expression::TSNonNullExpression(t) => rec(&t.expression),
        Expression::TSTypeAssertion(t) => rec(&t.expression),
        Expression::Identifier(id) => match id.name.as_str() {
            "Infinity" => EnumConst::Num(f64::INFINITY),
            "NaN" => EnumConst::Num(f64::NAN),
            name => lookup_member(members, name).unwrap_or(EnumConst::Unknown),
        },
        Expression::StaticMemberExpression(m) => match &m.object {
            Expression::Identifier(obj) => member_of(obj.name.as_str(), m.property.name.as_str()),
            _ => EnumConst::Unknown,
        },
        Expression::ComputedMemberExpression(m) => match (&m.object, &m.expression) {
            (Expression::Identifier(obj), Expression::StringLiteral(key)) => {
                member_of(obj.name.as_str(), key.value.as_str())
            }
            _ => EnumConst::Unknown,
        },
        Expression::UnaryExpression(u) => match (u.operator, rec(&u.argument)) {
            (U::UnaryNegation, EnumConst::Num(n)) => EnumConst::Num(-n),
            (U::UnaryPlus, EnumConst::Num(n)) => EnumConst::Num(n),
            (U::BitwiseNot, EnumConst::Num(n)) => EnumConst::Num(!js_to_int32(n) as f64),
            _ => EnumConst::Unknown,
        },
        Expression::BinaryExpression(b) => match (rec(&b.left), rec(&b.right)) {
            (EnumConst::Num(l), EnumConst::Num(r)) => {
                let (li, ri) = (js_to_int32(l), js_to_int32(r));
                let shift = (ri as u32) & 31;
                EnumConst::Num(match b.operator {
                    B::Addition => l + r,
                    B::Subtraction => l - r,
                    B::Multiplication => l * r,
                    B::Division => l / r,
                    B::Remainder => l % r,
                    B::Exponential => l.powf(r),
                    B::BitwiseOR => (li | ri) as f64,
                    B::BitwiseAnd => (li & ri) as f64,
                    B::BitwiseXOR => (li ^ ri) as f64,
                    B::ShiftLeft => li.wrapping_shl(shift) as f64,
                    B::ShiftRight => (li >> shift) as f64,
                    B::ShiftRightZeroFill => ((li as u32) >> shift) as f64,
                    _ => return EnumConst::Unknown,
                })
            }
            (EnumConst::Str, _) | (_, EnumConst::Str) if b.operator == B::Addition => {
                EnumConst::Str
            }
            _ => EnumConst::Unknown,
        },
        _ => EnumConst::Unknown,
    }
}

fn is_identifier_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c == '$' || oxc::syntax::identifier::is_identifier_start(c))
        && chars.all(oxc::syntax::identifier::is_identifier_part)
}

/// The TypeScript value declaration (`enum` / `namespace` / `import =`) a
/// statement carries, looking through `export`.
enum TsValueDecl<'a, 'b> {
    Enum(&'b TSEnumDeclaration<'a>),
    Namespace(&'b TSModuleDeclaration<'a>),
    ImportEquals(&'b TSImportEqualsDeclaration<'a>),
}

fn ts_value_decl<'a, 'b>(stmt: &'b Statement<'a>) -> Option<TsValueDecl<'a, 'b>> {
    match stmt {
        Statement::TSEnumDeclaration(e) => Some(TsValueDecl::Enum(e)),
        Statement::TSModuleDeclaration(m) => Some(TsValueDecl::Namespace(m)),
        Statement::TSImportEqualsDeclaration(i) => Some(TsValueDecl::ImportEquals(i)),
        Statement::ExportNamedDeclaration(d) => match d.declaration.as_ref()? {
            Declaration::TSEnumDeclaration(e) => Some(TsValueDecl::Enum(e)),
            Declaration::TSModuleDeclaration(m) => Some(TsValueDecl::Namespace(m)),
            Declaration::TSImportEqualsDeclaration(i) => Some(TsValueDecl::ImportEquals(i)),
            _ => None,
        },
        _ => None,
    }
}

/// Does `stmt` declare a function or class named `name`? (A namespace may
/// merge with one; the function/class then owns the binding.)
fn binds_fn_or_class(stmt: &Statement, name: &str) -> bool {
    let named = |id: &Option<BindingIdentifier>| id.as_ref().is_some_and(|i| i.name == name);
    match stmt {
        Statement::FunctionDeclaration(f) => f.body.is_some() && named(&f.id),
        Statement::ClassDeclaration(c) => named(&c.id),
        Statement::ExportNamedDeclaration(d) => match &d.declaration {
            Some(Declaration::FunctionDeclaration(f)) => f.body.is_some() && named(&f.id),
            Some(Declaration::ClassDeclaration(c)) => named(&c.id),
            _ => false,
        },
        Statement::ExportDefaultDeclaration(d) => match &d.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                f.body.is_some() && named(&f.id)
            }
            ExportDefaultDeclarationKind::ClassDeclaration(c) => named(&c.id),
            _ => false,
        },
        _ => false,
    }
}

fn namespace_name<'b>(m: &'b TSModuleDeclaration) -> Option<&'b str> {
    match &m.id {
        TSModuleDeclarationName::Identifier(id) => Some(id.name.as_str()),
        TSModuleDeclarationName::StringLiteral(_) => None,
    }
}

impl Compiler {
    // ---- import / export elision --------------------------------------

    /// An `import` declaration that requests nothing: `import type …`, an
    /// ambient specifier, or a TypeScript import whose every binding is
    /// type-only / unused as a value.
    pub(super) fn import_decl_elided(&self, d: &ImportDeclaration) -> bool {
        if d.import_kind.is_type()
            || self
                .ambient_modules
                .iter()
                .any(|m| m == d.source.value.as_str())
        {
            return true;
        }
        match &d.specifiers {
            Some(specs) if !specs.is_empty() => specs.iter().all(|s| self.import_spec_elided(s)),
            _ => false,
        }
    }

    pub(super) fn import_spec_elided(&self, spec: &ImportDeclarationSpecifier) -> bool {
        let local = match spec {
            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                if s.import_kind.is_type() {
                    return true;
                }
                &s.local
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => &s.local,
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => &s.local,
        };
        self.ts.elided_bindings.contains(&local.span.start)
    }

    pub(super) fn export_spec_elided(&self, spec: &ExportSpecifier) -> bool {
        spec.export_kind.is_type() || self.ts.elided_exports.contains(&spec.span.start)
    }

    /// Statements that compile to nothing: the syntactic set
    /// ([`ambient_stmt`]) plus the ones only the semantic pass can identify.
    pub(super) fn ts_erased_stmt(&self, stmt: &Statement) -> bool {
        if ambient_stmt(stmt) {
            return true;
        }
        match stmt {
            Statement::TSImportEqualsDeclaration(d) => {
                self.ts.elided_bindings.contains(&d.id.span.start)
            }
            Statement::ExportDefaultDeclaration(d) => {
                self.ts.elided_exports.contains(&d.span.start)
            }
            _ => false,
        }
    }

    // ---- hoisting ------------------------------------------------------

    /// Pre-declare the binding of an `enum` / `namespace` / `import =`
    /// statement at scope entry (called from `hoist_lexical`, so hoisted
    /// function closures capture the real cell). Enum and namespace bindings
    /// start as `undefined` — the declaration statement creates the object
    /// on first execution and *merges* into it afterwards.
    pub(super) fn hoist_ts_decl(&mut self, stmt: &Statement, all: &[Statement]) {
        let (name, is_alias) = match ts_value_decl(stmt) {
            Some(TsValueDecl::Enum(e)) => (e.id.name.as_str(), false),
            Some(TsValueDecl::Namespace(m)) => match namespace_name(m) {
                Some(n) => (n, false),
                None => return,
            },
            Some(TsValueDecl::ImportEquals(i)) => {
                if self.ts.elided_bindings.contains(&i.id.span.start) {
                    return;
                }
                (i.id.name.as_str(), true)
            }
            None => return,
        };
        if self.current_scope_cell(name).is_some()
            || all.iter().any(|other| binds_fn_or_class(other, name))
        {
            return;
        }
        if is_alias {
            // `import A = B.C` is a const-like alias, initialized in place.
            self.declare_lexical_tdz(name, true);
            return;
        }
        self.declare_lexical_tdz(name, false);
        self.emit(Op::LoadUndefined);
        self.store_binding(name);
    }

    /// Load the enum/namespace object bound to `name`, creating (and
    /// binding) a fresh object when this is its first declaration — the
    /// `N || (N = {})` of TypeScript's emit — and park it in a temp cell.
    fn emit_ts_container(&mut self, name: &str) -> u32 {
        self.load_binding(name);
        let have = self.emit(Op::JumpIfTruthyPeek(0));
        self.emit(Op::Pop);
        self.emit(Op::NewObject);
        self.emit(Op::Dup);
        self.store_binding(name);
        let end = self.here();
        self.patch_jump(have, end);
        let cell = self.temp();
        self.emit(Op::InitCell(cell));
        cell
    }

    // ---- enum ----------------------------------------------------------

    /// `enum E { A, B = 4, C, S = "s" }` → an object with a forward mapping
    /// per member and a reverse mapping (`E[0] === "A"`) per non-string
    /// member. Initializers see earlier members as plain identifiers; each
    /// member is a block-scoped binding for the duration of the enum body.
    pub(super) fn compile_ts_enum(&mut self, d: &TSEnumDeclaration) -> R {
        if d.declare {
            return Ok(());
        }
        let enum_name = d.id.name.as_str().to_string();
        let obj = self.emit_ts_container(&enum_name);
        self.enter_scope(false);
        let mut known = self.enum_members.remove(&enum_name).unwrap_or_default();
        // A merged declaration: members of the earlier parts are in scope.
        for (member, _) in &known {
            if is_identifier_name(member) && self.current_scope_cell(member).is_none() {
                let cell = self.declare(member, false);
                self.emit(Op::LoadCell(obj));
                let k = self.str_const(member);
                self.emit(Op::GetProp(k));
                self.emit(Op::InitCell(cell));
            }
        }
        let mut prev: Option<f64> = Some(-1.0);
        let result = (|| {
            for m in &d.body.members {
                self.set_pos(m.span.start);
                let member: String = match &m.id {
                    TSEnumMemberName::Identifier(i) => i.name.as_str().to_string(),
                    TSEnumMemberName::String(s) | TSEnumMemberName::ComputedString(s) => {
                        s.value.as_str().to_string()
                    }
                    TSEnumMemberName::ComputedTemplateString(t) => t
                        .quasis
                        .first()
                        .map(|q| {
                            q.value
                                .cooked
                                .as_ref()
                                .map_or(q.value.raw.as_str(), |c| c.as_str())
                                .to_string()
                        })
                        .unwrap_or_default(),
                };
                let konst = match &m.initializer {
                    Some(init) => {
                        let k = eval_enum_const(init, &enum_name, &known, &self.enum_members);
                        self.compile_expr(init)?;
                        k
                    }
                    None => match prev {
                        Some(p) => {
                            self.load_num(p + 1.0);
                            EnumConst::Num(p + 1.0)
                        }
                        None => {
                            return Err(format!(
                                "SyntaxError: Enum member '{member}' must have an initializer"
                            ));
                        }
                    },
                };
                // The member's own binding, visible to later initializers.
                let cell = if is_identifier_name(&member) {
                    self.declare(&member, false)
                } else {
                    self.temp()
                };
                self.emit(Op::InitCell(cell));
                // E["A"] = value
                self.emit(Op::LoadCell(obj));
                self.load_str(&member);
                self.emit(Op::LoadCell(cell));
                self.emit(Op::SetPropDynamic);
                self.emit(Op::Pop);
                // E[value] = "A"
                if konst != EnumConst::Str {
                    self.emit(Op::LoadCell(obj));
                    self.emit(Op::LoadCell(cell));
                    self.load_str(&member);
                    self.emit(Op::SetPropDynamic);
                    self.emit(Op::Pop);
                }
                prev = match konst {
                    EnumConst::Num(n) => Some(n),
                    _ => None,
                };
                known.push((member, konst));
            }
            Ok(())
        })();
        self.exit_scope();
        self.enum_members.insert(enum_name, known);
        result
    }

    // ---- namespace -----------------------------------------------------

    /// `namespace N { … }` → an object `N` (merged across declarations, and
    /// with a same-named function/class/enum); the body runs once, in its
    /// own block scope, and every `export`ed declaration is assigned onto
    /// the object as it is initialized.
    pub(super) fn compile_ts_namespace(&mut self, m: &TSModuleDeclaration) -> R {
        if !namespace_instantiated(m) {
            return Ok(());
        }
        let Some(name) = namespace_name(m) else {
            return Ok(());
        };
        let name = name.to_string();
        let obj = self.emit_ts_container(&name);
        let Some(body) = &m.body else {
            return Ok(());
        };
        self.enter_scope(false);
        let saved = self.ns_target.replace(obj);
        let result = self.compile_ts_namespace_body(body);
        self.ns_target = saved;
        self.exit_scope();
        result
    }

    /// Bind `name` as a local of the current namespace body, seeded from
    /// the namespace object (so `export namespace B` / `export enum E`
    /// merge with an earlier `N.B` from another `namespace N` block).
    fn ns_seed_container(&mut self, name: &str) {
        let Some(obj) = self.ns_target else { return };
        self.emit(Op::LoadCell(obj));
        let k = self.str_const(name);
        self.emit(Op::GetProp(k));
        self.store_binding(name);
    }

    fn compile_ts_namespace_body(&mut self, body: &TSModuleDeclarationBody) -> R {
        match body {
            // `namespace A.B { … }` ≡ `namespace A { export namespace B { … } }`
            TSModuleDeclarationBody::TSModuleDeclaration(inner) => {
                let Some(inner_name) = namespace_name(inner) else {
                    return Ok(());
                };
                let inner_name = inner_name.to_string();
                let cell = self.declare(&inner_name, false);
                self.emit(Op::LoadUndefined);
                self.emit(Op::InitCell(cell));
                self.ns_seed_container(&inner_name);
                self.compile_ts_namespace(inner)?;
                self.ns_export(&inner_name, &inner_name);
                Ok(())
            }
            TSModuleDeclarationBody::TSModuleBlock(block) => {
                let stmts: &[Statement] = &block.body;
                self.hoist_lexical(stmts);
                for s in stmts {
                    if let Statement::ExportNamedDeclaration(e) = s {
                        match &e.declaration {
                            Some(Declaration::TSEnumDeclaration(d)) if !d.declare => {
                                self.ns_seed_container(d.id.name.as_str());
                            }
                            Some(Declaration::TSModuleDeclaration(d))
                                if namespace_instantiated(d) =>
                            {
                                if let Some(n) = namespace_name(d) {
                                    self.ns_seed_container(n);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                self.hoist_funcs(stmts)?;
                // Exported functions are hoisted: publish them up front so
                // code earlier in the body can already reach `N.f`.
                for s in stmts {
                    if let Statement::ExportNamedDeclaration(e) = s {
                        if let Some(Declaration::FunctionDeclaration(f)) = &e.declaration {
                            if let (Some(id), true) = (&f.id, f.body.is_some()) {
                                self.ns_export(id.name.as_str(), id.name.as_str());
                            }
                        }
                    }
                }
                for s in stmts {
                    self.compile_stmt(s)?;
                }
                Ok(())
            }
        }
    }

    /// `N.<exported> = <local>` for the namespace being compiled.
    fn ns_export(&mut self, local: &str, exported: &str) {
        let Some(obj) = self.ns_target else { return };
        self.emit(Op::LoadCell(obj));
        self.load_binding(local);
        let k = self.str_const(exported);
        self.emit(Op::SetProp(k));
        self.emit(Op::Pop);
    }

    /// An `export` statement inside a namespace body: compile the
    /// declaration, then publish each bound name on the namespace object.
    pub(super) fn compile_ns_export(&mut self, d: &ExportNamedDeclaration) -> R {
        if let Some(decl) = &d.declaration {
            if matches!(decl, Declaration::FunctionDeclaration(_)) {
                return Ok(()); // hoisted and published at body entry
            }
            self.compile_declaration(decl)?;
            for name in super::declaration_bound_names(decl) {
                self.ns_export(&name, &name);
            }
            return Ok(());
        }
        for spec in &d.specifiers {
            if self.export_spec_elided(spec) {
                continue;
            }
            let local = super::module_export_name(&spec.local);
            let exported = super::module_export_name(&spec.exported);
            self.ns_export(&local, &exported);
        }
        Ok(())
    }

    // ---- import A = B.C ------------------------------------------------

    fn compile_ts_entity_name(&mut self, name: &TSTypeName) {
        match name {
            TSTypeName::IdentifierReference(id) => self.load_binding(id.name.as_str()),
            TSTypeName::QualifiedName(q) => {
                self.compile_ts_entity_name(&q.left);
                let k = self.str_const(q.right.name.as_str());
                self.emit(Op::GetProp(k));
            }
            TSTypeName::ThisExpression(_) => self.load_binding("%this"),
        }
    }

    /// `import A = B.C;` — a const alias for a namespace member.
    pub(super) fn compile_ts_import_equals(&mut self, d: &TSImportEqualsDeclaration) -> R {
        if d.import_kind.is_type() || self.ts.elided_bindings.contains(&d.id.span.start) {
            return Ok(());
        }
        match &d.module_reference {
            TSModuleReference::ExternalModuleReference(_) => {
                return Err(
                    "`import x = require(...)` is CommonJS-only; use `import x from \"...\"` \
                     (chidori loads modules as ES modules)"
                        .into(),
                );
            }
            TSModuleReference::IdentifierReference(id) => self.load_binding(id.name.as_str()),
            TSModuleReference::QualifiedName(q) => {
                self.compile_ts_entity_name(&q.left);
                let k = self.str_const(q.right.name.as_str());
                self.emit(Op::GetProp(k));
            }
        }
        // Initialize the const alias in place (its TDZ cell was declared by
        // `hoist_ts_decl`; closures hoisted above may already capture it).
        let name = d.id.name.as_str();
        match self.current_scope_cell(name) {
            Some(cell) => self.emit(Op::StoreCell(cell)),
            None => {
                let cell = self.declare_kind(name, false, true);
                self.emit(Op::InitCell(cell))
            }
        };
        Ok(())
    }

    // ---- assignment through type wrappers ------------------------------
    //
    // `x! = v`, `(o.p as T) += v`, `(<T>x)++`: the parser keeps the wrapper
    // on the target. It has no runtime meaning, so the write goes to the
    // reference underneath.

    /// Evaluate the reference components of the target under the wrappers
    /// (once, before the right-hand side).
    fn ts_ref_prepare(&mut self, target: &Expression) -> Result<TsRef, String> {
        match target.get_inner_expression() {
            Expression::Identifier(id) => Ok(TsRef::Name(id.name.as_str().to_string())),
            Expression::StaticMemberExpression(m) if !matches!(m.object, Expression::Super(_)) => {
                self.compile_expr(&m.object)?;
                let obj = self.temp();
                self.emit(Op::InitCell(obj));
                Ok(TsRef::Static(obj, self.str_const(m.property.name.as_str())))
            }
            Expression::ComputedMemberExpression(m)
                if !matches!(m.object, Expression::Super(_)) =>
            {
                self.compile_expr(&m.object)?;
                let obj = self.temp();
                self.emit(Op::InitCell(obj));
                self.compile_expr(&m.expression)?;
                self.emit(Op::ToPropertyKey);
                let key = self.temp();
                self.emit(Op::InitCell(key));
                Ok(TsRef::Computed(obj, key))
            }
            _ => Err("SyntaxError: Invalid assignment target".to_string()),
        }
    }

    /// `[]` → `[value]`
    fn ts_ref_load(&mut self, r: &TsRef) {
        match r {
            TsRef::Name(name) => self.load_binding(name),
            TsRef::Static(obj, k) => {
                self.emit(Op::LoadCell(*obj));
                self.emit(Op::GetProp(*k));
            }
            TsRef::Computed(obj, key) => {
                self.emit(Op::LoadCell(*obj));
                self.emit(Op::LoadCell(*key));
                self.emit(Op::GetPropDynamic);
            }
        }
    }

    /// `[value]` → `[value]`, writing it through the reference.
    fn ts_ref_store_keep(&mut self, r: &TsRef) {
        match r {
            TsRef::Name(name) => {
                self.emit(Op::Dup);
                self.store_binding_assign(name);
            }
            TsRef::Static(obj, k) => {
                let v = self.temp();
                self.emit(Op::InitCell(v));
                self.emit(Op::LoadCell(*obj));
                self.emit(Op::LoadCell(v));
                self.emit(Op::SetProp(*k));
            }
            TsRef::Computed(obj, key) => {
                let v = self.temp();
                self.emit(Op::InitCell(v));
                self.emit(Op::LoadCell(*obj));
                self.emit(Op::LoadCell(*key));
                self.emit(Op::LoadCell(v));
                self.emit(Op::SetPropDynamic);
            }
        }
    }

    pub(super) fn compile_ts_wrapped_assignment(
        &mut self,
        target: &Expression,
        a: &AssignmentExpression,
    ) -> R {
        use oxc::syntax::operator::AssignmentOperator as A;
        let r = self.ts_ref_prepare(target)?;
        match a.operator {
            A::Assign => {
                self.compile_expr(&a.right)?;
                self.ts_ref_store_keep(&r);
            }
            A::LogicalAnd | A::LogicalOr | A::LogicalNullish => {
                self.ts_ref_load(&r);
                let skip = match a.operator {
                    A::LogicalAnd => self.emit(Op::JumpIfFalsyPeek(0)),
                    A::LogicalOr => self.emit(Op::JumpIfTruthyPeek(0)),
                    _ => self.emit(Op::JumpIfNullishPeek(0)),
                };
                self.emit(Op::Pop);
                self.compile_expr(&a.right)?;
                self.ts_ref_store_keep(&r);
                let end = self.here();
                self.patch_jump(skip, end);
            }
            op => {
                self.ts_ref_load(&r);
                self.compile_expr(&a.right)?;
                self.emit(super::compound_op(op));
                self.ts_ref_store_keep(&r);
            }
        }
        Ok(())
    }

    /// Destructuring into a wrapped target: `[value]` → `[]`.
    pub(super) fn assign_ts_wrapped_target(&mut self, target: &Expression) -> R {
        let v = self.temp();
        self.emit(Op::InitCell(v));
        let r = self.ts_ref_prepare(target)?;
        self.emit(Op::LoadCell(v));
        self.ts_ref_store_keep(&r);
        self.emit(Op::Pop);
        Ok(())
    }

    pub(super) fn compile_ts_wrapped_update(
        &mut self,
        target: &Expression,
        inc: bool,
        prefix: bool,
    ) -> R {
        let r = self.ts_ref_prepare(target)?;
        self.ts_ref_load(&r);
        self.emit(Op::ToNumeric);
        let step = if inc { Op::Inc } else { Op::Dec };
        if prefix {
            self.emit(step);
            self.ts_ref_store_keep(&r);
        } else {
            let old = self.temp();
            self.emit(Op::Dup);
            self.emit(Op::InitCell(old));
            self.emit(step);
            self.ts_ref_store_keep(&r);
            self.emit(Op::Pop);
            self.emit(Op::LoadCell(old));
        }
        Ok(())
    }
}

/// A resolved assignment reference under TypeScript wrappers.
enum TsRef {
    Name(String),
    /// (object temp cell, property-name const)
    Static(u32, u32),
    /// (object temp cell, key temp cell)
    Computed(u32, u32),
}
