//! Native JSX lowering.
//!
//! A JSX element compiles DIRECTLY to the bytecode of the classic-runtime
//! call it denotes — `<A b={c}>x</A>` runs as
//! `React.createElement(A, { b: c }, "x")` — with no intermediate JavaScript
//! text or rewritten tree. The factory and fragment default to
//! `React.createElement` / `React.Fragment` and honor the standard
//! `/** @jsx h */` and `/** @jsxFrag Fragment */` pragma comments.
//!
//! Text handling matches TypeScript/Babel: lines are trimmed, blank lines
//! dropped, the rest joined with single spaces, and XML/HTML character
//! references (`&amp;`, `&#123;`, `&#x1F600;`) decoded.

use oxc::ast::ast::*;
use oxc::syntax::identifier::is_white_space_single_line;
use oxc::syntax::line_terminator::is_line_terminator;
use oxc::syntax::xml_entities::XML_ENTITIES;

use super::{Compiler, SourceLang, R};
use crate::bytecode::Op;

/// The JSX factory and fragment as dotted paths (`["React",
/// "createElement"]`).
#[derive(Debug, Clone)]
pub(super) struct JsxPragmas {
    enabled: bool,
    factory: Vec<String>,
    fragment: Vec<String>,
}

impl Default for JsxPragmas {
    fn default() -> Self {
        JsxPragmas {
            enabled: false,
            factory: vec!["React".into(), "createElement".into()],
            fragment: vec!["React".into(), "Fragment".into()],
        }
    }
}

fn parse_pragma_path(text: &str) -> Option<Vec<String>> {
    let word = text.split_whitespace().next()?;
    let word = word.trim_end_matches("*/");
    let parts: Vec<String> = word.split('.').map(str::to_string).collect();
    let valid = |p: &String| {
        let mut chars = p.chars();
        chars
            .next()
            .is_some_and(|c| c == '_' || c == '$' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
    };
    (!parts.is_empty() && parts.iter().all(valid)).then_some(parts)
}

impl JsxPragmas {
    pub(super) fn from_program(program: &Program, lang: SourceLang) -> JsxPragmas {
        let mut pragmas = JsxPragmas {
            enabled: lang.is_jsx(),
            ..JsxPragmas::default()
        };
        if !pragmas.enabled {
            return pragmas;
        }
        for comment in &program.comments {
            let text = comment.span.source_text(program.source_text);
            // `@jsxFrag` first: `@jsx` is a prefix of it.
            if let Some(i) = text.find("@jsxFrag") {
                if let Some(path) = parse_pragma_path(&text[i + "@jsxFrag".len()..]) {
                    pragmas.fragment = path;
                }
            }
            let mut rest = text;
            while let Some(i) = rest.find("@jsx") {
                let after = &rest[i + "@jsx".len()..];
                if after.starts_with(char::is_whitespace) {
                    if let Some(path) = parse_pragma_path(after) {
                        pragmas.factory = path;
                    }
                    break;
                }
                rest = after;
            }
        }
        pragmas
    }

    /// Is `name` the root binding of the factory or fragment — and therefore
    /// implicitly used by every JSX element in a JSX source?
    pub(super) fn uses_binding(&self, name: &str) -> bool {
        self.enabled
            && (self.factory.first().is_some_and(|f| f == name)
                || self.fragment.first().is_some_and(|f| f == name))
    }
}

/// Decode XML/HTML character references in JSX text or a JSX string
/// attribute. Unknown references are kept verbatim.
fn decode_entities(s: &str, out: &mut String) {
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        // The reference ends at the next `;` — unless another `&` starts
        // first, in which case this one is literal.
        let end = after.find([';', '&']);
        match end {
            Some(i) if after.as_bytes()[i] == b';' => {
                let word = &after[..i];
                let decoded = if let Some(num) = word.strip_prefix('#') {
                    match num.strip_prefix('x') {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => num.parse::<u32>().ok(),
                    }
                    .and_then(char::from_u32)
                } else {
                    XML_ENTITIES.get(word).copied()
                };
                match decoded {
                    Some(c) => out.push(c),
                    None => {
                        out.push('&');
                        out.push_str(word);
                        out.push(';');
                    }
                }
                rest = &after[i + 1..];
            }
            _ => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
}

/// JSX child text → the string it contributes, or `None` when it is only
/// inter-element whitespace. Each line is trimmed (the first only on the
/// right, the last only on the left), empty lines vanish, and the remaining
/// lines join with a single space.
fn jsx_text(text: &str) -> Option<String> {
    let mut out: Option<String> = None;
    let mut push_line = |line: &str| {
        let acc = out.get_or_insert_with(String::new);
        if !acc.is_empty() {
            acc.push(' ');
        }
        decode_entities(line, acc);
    };
    let mut first: Option<usize> = Some(0);
    let mut last: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if is_line_terminator(c) {
            if let (Some(f), Some(l)) = (first, last) {
                push_line(&text[f..l]);
            }
            first = None;
            // A line that is only whitespace contributes nothing.
            last = None;
        } else if !is_white_space_single_line(c) {
            last = Some(i + c.len_utf8());
            if first.is_none() {
                first = Some(i);
            }
        }
    }
    if let Some(f) = first {
        // The final line keeps its trailing whitespace (it abuts a tag).
        let line = &text[f..];
        if !line.is_empty() {
            push_line(line);
        }
    }
    out
}

/// One compiled child argument.
enum Child<'a, 'b> {
    Text(String),
    Expr(&'b Expression<'a>),
    Element(&'b JSXElement<'a>),
    Fragment(&'b JSXFragment<'a>),
    Spread(&'b Expression<'a>),
}

fn collect_children<'a, 'b>(children: &'b [JSXChild<'a>]) -> Vec<Child<'a, 'b>> {
    let mut out = Vec::with_capacity(children.len());
    for child in children {
        match child {
            JSXChild::Text(t) => {
                if let Some(s) = jsx_text(t.value.as_str()) {
                    out.push(Child::Text(s));
                }
            }
            JSXChild::Element(e) => out.push(Child::Element(e)),
            JSXChild::Fragment(f) => out.push(Child::Fragment(f)),
            JSXChild::ExpressionContainer(c) => {
                if let Some(e) = c.expression.as_expression() {
                    out.push(Child::Expr(e));
                }
            }
            JSXChild::Spread(s) => out.push(Child::Spread(&s.expression)),
        }
    }
    out
}

fn namespaced(n: &JSXNamespacedName) -> String {
    format!("{}:{}", n.namespace.name, n.name.name)
}

impl Compiler {
    /// Push `[callee, this]` for a dotted path call (`React.createElement`
    /// → callee `React.createElement`, this `React`; a bare `h` → this
    /// `undefined`).
    fn load_jsx_path_callee(&mut self, path: &[String]) {
        let (last, init) = path.split_last().expect("pragma path is non-empty");
        if init.is_empty() {
            self.load_binding(last);
            self.emit(Op::LoadUndefined);
            return;
        }
        self.load_binding(&init[0]);
        for seg in &init[1..] {
            let k = self.str_const(seg);
            self.emit(Op::GetProp(k));
        }
        self.emit(Op::Dup);
        let k = self.str_const(last);
        self.emit(Op::GetProp(k));
        self.emit(Op::Swap);
    }

    fn load_jsx_path_value(&mut self, path: &[String]) {
        self.load_binding(&path[0]);
        for seg in &path[1..] {
            let k = self.str_const(seg);
            self.emit(Op::GetProp(k));
        }
    }

    fn compile_jsx_member(&mut self, m: &JSXMemberExpression) {
        match &m.object {
            JSXMemberExpressionObject::IdentifierReference(id) => {
                self.load_binding(id.name.as_str())
            }
            JSXMemberExpressionObject::MemberExpression(inner) => self.compile_jsx_member(inner),
            JSXMemberExpressionObject::ThisExpression(_) => self.load_binding("%this"),
        }
        let k = self.str_const(m.property.name.as_str());
        self.emit(Op::GetProp(k));
    }

    /// The element type: a string for intrinsic (lowercase / namespaced)
    /// tags, the referenced value for components.
    fn compile_jsx_tag(&mut self, name: &JSXElementName) {
        match name {
            JSXElementName::Identifier(id) => self.load_str(id.name.as_str()),
            JSXElementName::IdentifierReference(id) => self.load_binding(id.name.as_str()),
            JSXElementName::NamespacedName(n) => {
                let s = namespaced(n);
                self.load_str(&s);
            }
            JSXElementName::MemberExpression(m) => self.compile_jsx_member(m),
            JSXElementName::ThisExpression(_) => self.load_binding("%this"),
        }
    }

    fn compile_jsx_attr_value(&mut self, value: Option<&JSXAttributeValue>) -> R {
        match value {
            None => {
                self.emit(Op::LoadTrue);
            }
            Some(JSXAttributeValue::StringLiteral(s)) => {
                let mut decoded = String::with_capacity(s.value.len());
                decode_entities(s.value.as_str(), &mut decoded);
                self.load_str(&decoded);
            }
            Some(JSXAttributeValue::ExpressionContainer(c)) => match c.expression.as_expression() {
                Some(e) => self.compile_expr(e)?,
                None => {
                    self.emit(Op::LoadTrue);
                }
            },
            Some(JSXAttributeValue::Element(e)) => self.compile_jsx_element(e)?,
            Some(JSXAttributeValue::Fragment(f)) => self.compile_jsx_fragment(f)?,
        }
        Ok(())
    }

    /// The props argument: `null` without attributes, else an object built
    /// in source order (spread attributes copy own enumerable properties,
    /// later attributes win).
    fn compile_jsx_props(&mut self, attrs: &[JSXAttributeItem]) -> R {
        if attrs.is_empty() {
            self.emit(Op::LoadNull);
            return Ok(());
        }
        self.emit(Op::NewObject);
        for attr in attrs {
            match attr {
                JSXAttributeItem::Attribute(a) => {
                    let key = match &a.name {
                        JSXAttributeName::Identifier(id) => id.name.as_str().to_string(),
                        JSXAttributeName::NamespacedName(n) => namespaced(n),
                    };
                    self.load_str(&key);
                    self.compile_jsx_attr_value(a.value.as_ref())?;
                    self.emit(Op::DefineField);
                }
                JSXAttributeItem::SpreadAttribute(s) => {
                    self.compile_expr(&s.argument)?;
                    self.emit(Op::ObjectSpread);
                }
            }
        }
        Ok(())
    }

    fn compile_jsx_child(&mut self, child: &Child) -> R {
        match child {
            Child::Text(s) => self.load_str(s),
            Child::Expr(e) => self.compile_expr(e)?,
            Child::Element(e) => self.compile_jsx_element(e)?,
            Child::Fragment(f) => self.compile_jsx_fragment(f)?,
            Child::Spread(e) => self.compile_expr(e)?,
        }
        Ok(())
    }

    /// Emit the factory call. `tag` pushes the element type; `attrs` are
    /// the opening element's attributes (empty for a fragment).
    fn compile_jsx_call(
        &mut self,
        pos: u32,
        tag: impl FnOnce(&mut Self),
        attrs: &[JSXAttributeItem],
        children: &[JSXChild],
    ) -> R {
        let factory = self.jsx.factory.clone();
        self.load_jsx_path_callee(&factory); // [callee, this]
        let children = collect_children(children);
        let has_spread = children.iter().any(|c| matches!(c, Child::Spread(_)));
        if !has_spread {
            tag(self);
            self.compile_jsx_props(attrs)?;
            for child in &children {
                self.compile_jsx_child(child)?;
            }
            self.set_pos(pos);
            self.emit(Op::Call(2 + children.len() as u32));
        } else {
            // `<a>{...xs}</a>`: build the argument list, spreading in place.
            self.emit(Op::NewArray(0));
            self.array_push_value(|c| {
                tag(c);
                Ok(())
            })?;
            self.array_push_value(|c| c.compile_jsx_props(attrs))?;
            for child in &children {
                if let Child::Spread(e) = child {
                    self.compile_expr(e)?;
                    self.emit(Op::ArraySpread);
                } else {
                    self.array_push_value(|c| c.compile_jsx_child(child))?;
                }
            }
            self.set_pos(pos);
            self.emit(Op::CallSpread);
        }
        Ok(())
    }

    pub(super) fn compile_jsx_element(&mut self, el: &JSXElement) -> R {
        let opening = &el.opening_element;
        self.compile_jsx_call(
            el.span.start,
            |c| c.compile_jsx_tag(&opening.name),
            &opening.attributes,
            &el.children,
        )
    }

    pub(super) fn compile_jsx_fragment(&mut self, frag: &JSXFragment) -> R {
        let fragment = self.jsx.fragment.clone();
        self.compile_jsx_call(
            frag.span.start,
            |c| c.load_jsx_path_value(&fragment),
            &[],
            &frag.children,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_trimmed_per_line_and_joined() {
        assert_eq!(jsx_text("hello"), Some("hello".into()));
        assert_eq!(jsx_text("  hello  "), Some("  hello  ".into()));
        assert_eq!(jsx_text("\n   "), None);
        assert_eq!(jsx_text("\n  a\n  b  \n"), Some("a b".into()));
        assert_eq!(jsx_text("a \n b"), Some("a b".into()));
        assert_eq!(jsx_text(" a\n"), Some(" a".into()));
        assert_eq!(jsx_text("\na "), Some("a ".into()));
    }

    #[test]
    fn entities_decode() {
        let mut s = String::new();
        decode_entities("a &amp; b &lt;&#65;&#x42;&nbsp;&bogus; & c &", &mut s);
        assert_eq!(s, "a & b <AB\u{a0}&bogus; & c &");
    }

    #[test]
    fn pragma_paths() {
        assert_eq!(parse_pragma_path(" h */"), Some(vec!["h".to_string()]));
        assert_eq!(
            parse_pragma_path(" Preact.h"),
            Some(vec!["Preact".to_string(), "h".to_string()])
        );
        assert_eq!(parse_pragma_path(" 1x"), None);
    }
}
