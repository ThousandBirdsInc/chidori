//! A self-contained, pure-Rust backtracking regular-expression engine plus the
//! `Vm::make_regexp` builder that the bytecode compiler calls for regexp
//! literals.
//!
//! The matcher works over `&[u16]` UTF-16 code units (the JS string model): in
//! non-unicode mode it steps per code unit (lone surrogates are matchable), and
//! in unicode (`u`/`v`) mode it reads code points (a surrogate pair is one
//! unit). All reported match/capture offsets are code-unit offsets. The pattern
//! parser still scans `&[char]` source but stores atoms as `u32` code points, so
//! a lone-surrogate pattern atom (`\uD800`) is representable. It supports the
//! common JS subset:
//!
//!   * literals and escaped metacharacters
//!   * the dot `.` (any char except line terminators, unless the `s` flag is set)
//!   * character classes `[...]` / `[^...]` with ranges and the class escapes
//!     `\d \D \w \W \s \S`
//!   * the escapes `\n \t \r \f \v \0`, control escapes `\cX`, hex `\xHH`,
//!     unicode `\uHHHH` / `\u{...}`, octal escapes, identity escapes, and the
//!     `\b \B` word-boundary assertions
//!   * anchors `^` and `$` (line-aware under the `m` flag)
//!   * capturing groups `(...)`, non-capturing groups `(?:...)`, named capture
//!     groups `(?<name>...)` — including ES2025 duplicate names, which are legal
//!     exactly when the groups sharing a name sit in different alternatives of
//!     some enclosing disjunction (so at most one can ever participate)
//!   * lookahead `(?=...)` / `(?!...)` and lookbehind `(?<=...)` / `(?<!...)`
//!     (the latter implemented by trying to match the sub-pattern that *ends* at
//!     the current position — works for both fixed and variable width)
//!   * alternation `|`
//!   * quantifiers `*` `+` `?` `{n}` `{n,}` `{n,m}` and their lazy `?` variants
//!   * backreferences `\1` .. `\99` and named backreferences `\k<name>`
//!   * flags `g i m s y d`, and `u`/`v` (unicode mode: code-point iteration,
//!     surrogate-pair combining, and `\p{...}` property escapes)
//!   * Unicode property escapes `\p{...}` / `\P{...}` (unicode mode only)
//!
//! Unsupported constructs cause the parser to return an error, which surfaces as
//! a SyntaxError at `make_regexp` time rather than a panic. The matcher never
//! indexes out of bounds and bounds catastrophic backtracking with a shared step
//! budget.

use crate::value::*;
use crate::vm::Vm;

// =========================================================================
// Public API
// =========================================================================

/// The result of a successful match: code-unit-index span of the whole match
/// (`group 0`) plus each capture group's span (`None` when the group did not
/// participate).
#[derive(Clone, Debug)]
pub struct ReMatch {
    pub start: usize,
    pub end: usize,
    /// `groups[0]` is the whole match; `groups[i]` is capture group `i`.
    pub groups: Vec<Option<(usize, usize)>>,
}

/// The matcher ran out of budget (backtracking steps or recursion depth)
/// before it could *prove* a match or a non-match. Callers must surface this
/// as a catchable error — treating it as "no match" would silently return a
/// wrong answer for legitimate patterns that simply need more work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetExceeded;

impl BudgetExceeded {
    pub fn message(&self) -> &'static str {
        "regular expression exceeded its execution budget (pattern too complex for this input)"
    }
}

/// Compile `pattern`/`flags` and search `input` for a match at or after `start`
/// (unless the `y` sticky flag forces a match exactly at `start`). Returns
/// `Ok(None)` if the pattern is unsupported or no match is found, and
/// `Err(BudgetExceeded)` if the matcher could not decide within its budget.
pub fn regex_exec(
    pattern: &str,
    flags: &str,
    input: &[u16],
    start: usize,
) -> Result<Option<ReMatch>, BudgetExceeded> {
    let Ok(re) = compile_cached(pattern, flags) else {
        return Ok(None);
    };
    re.exec(input, start)
}

/// Compile through a thread-local `(pattern, flags)` → compiled-regex cache.
///
/// Every public entry point below re-derives `(pattern, flags)` strings from
/// the RegExp object and recompiles — so a regex literal in a loop previously
/// re-parsed its pattern on every iteration (`exec`, `test`, `match`,
/// `replace`, `split` all funnel through here). A compiled [`Regex`] is
/// immutable (`exec` takes `&self`; all match state lives in the per-call
/// `MatchCtx`/`Caps`), and compilation is a pure, deterministic function of
/// `(pattern, flags)` — so the cache is a pure performance side effect: a hit
/// returns exactly the value a fresh compile would. Keyed by the full strings
/// (hash + equality), success-only (errors are deterministic and cheap to
/// recompute), and bounded by clearing wholesale at a cap.
fn compile_cached(pattern: &str, flags: &str) -> Result<std::rc::Rc<Regex>, String> {
    thread_local! {
        // The regex asked for last. One `replace` asks twice (the group
        // names, then the match), and a loop asks for the same one every
        // time round: two short compares instead of hashing the pattern.
        static LAST: std::cell::RefCell<Option<std::rc::Rc<Regex>>> =
            const { std::cell::RefCell::new(None) };
    }
    let last = LAST.with(|last| {
        last.borrow()
            .as_ref()
            .filter(|re| *re.pattern == *pattern && *re.flag_text == *flags)
            .cloned()
    });
    if let Some(re) = last {
        return Ok(re);
    }
    let re = compile_cached_slow(pattern, flags)?;
    LAST.with(|last| *last.borrow_mut() = Some(re.clone()));
    Ok(re)
}

/// [`compile_cached`] past its one-entry front: the keyed cache, then the
/// compiler.
fn compile_cached_slow(pattern: &str, flags: &str) -> Result<std::rc::Rc<Regex>, String> {
    const CACHE_CAP: usize = 128;
    thread_local! {
        // pattern → the compiled regex for each flag string seen with it.
        // Looked up by borrowed `&str`s, so a hit allocates nothing.
        static REGEX_CACHE: std::cell::RefCell<
            std::collections::HashMap<String, Vec<(String, std::rc::Rc<Regex>)>>,
        > = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    REGEX_CACHE.with(|cache| {
        if let Some(re) = cache
            .borrow()
            .get(pattern)
            .and_then(|by_flags| by_flags.iter().find(|(f, _)| f == flags))
        {
            return Ok(re.1.clone());
        }
        let re = std::rc::Rc::new(Regex::compile(pattern, flags)?);
        let mut cache = cache.borrow_mut();
        if cache.len() >= CACHE_CAP && !cache.contains_key(pattern) {
            cache.clear();
        }
        cache
            .entry(pattern.to_string())
            .or_default()
            .push((flags.to_string(), re.clone()));
        Ok(re)
    })
}

/// A pattern's named capture groups: one entry per distinct name, in the order
/// the name is first declared, carrying every capture-group index that declares
/// it. ES2025 allows the same name on several groups as long as they live in
/// different alternatives, so at most one index per entry can have participated
/// in any single match — see [`participating_group`].
pub type GroupNames = Vec<(String, Vec<usize>)>;

/// The index of whichever group in `idxs` participated in `m`, if any. With
/// duplicate names the spec guarantees at most one can have participated (the
/// duplicates are in mutually exclusive alternatives, and a quantifier resets
/// its body's captures each iteration), so the first hit is the answer.
pub fn participating_group(m: &ReMatch, idxs: &[usize]) -> Option<(usize, usize)> {
    idxs.iter()
        .find_map(|i| m.groups.get(*i).copied().flatten())
}

/// Like [`regex_exec`], but additionally returns the `name -> group indices`
/// mapping declared by any named capture groups `(?<name>...)` in the pattern
/// (in declaration order). Callers (e.g. `RegExp.prototype.exec`) use this to
/// populate the `groups` object on a match result. The returned `ReMatch` is
/// identical to what `regex_exec` would produce; the names list is empty when
/// the pattern declares no named groups.
pub fn regex_exec_named(
    pattern: &str,
    flags: &str,
    input: &[u16],
    start: usize,
) -> Result<Option<(ReMatch, GroupNames)>, BudgetExceeded> {
    let Ok(re) = compile_cached(pattern, flags) else {
        return Ok(None);
    };
    let names = re.group_names.clone();
    Ok(re.exec(input, start)?.map(|m| (m, names)))
}

/// Returns the `name -> group indices` mapping for any named capture groups in
/// `pattern`/`flags`, or an empty list if there are none (or the pattern fails
/// to compile). Lets callers attach a `groups` object even on a `null` exec
/// where the match itself failed.
pub fn regexp_group_names(pattern: &str, flags: &str) -> GroupNames {
    match compile_cached(pattern, flags) {
        Ok(re) => re.group_names.clone(),
        Err(_) => Vec::new(),
    }
}

/// Returns true if `pattern`/`flags` parse with the supported subset. Used to
/// fail loudly (SyntaxError) on unsupported constructs.
pub fn regex_is_valid(pattern: &str, flags: &str) -> Result<(), String> {
    compile_cached(pattern, flags).map(|_| ())
}

// =========================================================================
// Flags
// =========================================================================

#[derive(Clone, Copy, Default)]
struct Flags {
    global: bool,
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
    sticky: bool,
    /// `u` or `v` (Unicode mode): enables property escapes `\p{...}` and makes
    /// otherwise-invalid escapes a SyntaxError rather than an identity escape.
    unicode: bool,
}

impl Flags {
    fn parse(flags: &str) -> Result<Flags, String> {
        let mut f = Flags::default();
        let mut seen = [false; 128];
        for c in flags.chars() {
            // A repeated flag is a SyntaxError.
            let idx = c as usize;
            if idx < 128 {
                if seen[idx] {
                    return Err(format!("Duplicate regular expression flag '{c}'"));
                }
                seen[idx] = true;
            }
            match c {
                'g' => f.global = true,
                'i' => f.ignore_case = true,
                'm' => f.multiline = true,
                's' => f.dot_all = true,
                'y' => f.sticky = true,
                'u' | 'v' => f.unicode = true,
                'd' => {} // hasIndices: accepted, no matcher effect here
                other => return Err(format!("Invalid regular expression flag '{other}'")),
            }
        }
        Ok(f)
    }
}

// =========================================================================
// AST
// =========================================================================

#[derive(Clone, Debug)]
enum Node {
    /// Matches the empty string.
    Empty,
    /// A single literal code point (`u32` so a lone surrogate `\uD800` is
    /// representable as a pattern atom, not just in the subject).
    Char(u32),
    /// `.` — any char (line terminators excluded unless dotAll).
    AnyChar,
    /// A character class.
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
    /// `^`
    Start,
    /// `$`
    End,
    /// `\b` (true) / `\B` (false).
    WordBoundary(bool),
    /// A group; `Some(idx)` for capturing groups, `None` for `(?:...)`.
    Group { idx: Option<usize>, node: Box<Node> },
    /// A lookaround assertion. `behind` selects lookbehind vs lookahead;
    /// `negative` selects the `!` form.
    Look {
        behind: bool,
        negative: bool,
        node: Box<Node>,
    },
    /// Alternation `a|b|c`.
    Alt(Vec<Node>),
    /// Sequence of nodes.
    Concat(Vec<Node>),
    /// Quantified subpattern.
    Repeat {
        node: Box<Node>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
        /// Inclusive range of capture-group indices declared inside `node`
        /// (`None` when the body captures nothing). RepeatMatcher resets these
        /// slots at the start of every iteration, so a group that matched in an
        /// earlier iteration reads as "did not participate" in a later one.
        body_caps: Option<(usize, usize)>,
    },
    /// Backreference `\1` .. `\99` or named `\k<name>` (resolved to an index).
    Backref(usize),
    /// A named backreference `\k<name>` whose name is declared by more than one
    /// capture group (ES2025 duplicate names). At most one of them can have
    /// participated; that one's capture is matched, and if none did the
    /// backreference matches the empty string.
    BackrefMulti(std::rc::Rc<Vec<usize>>),
}

#[derive(Clone, Debug)]
enum ClassItem {
    Char(u32),
    Range(u32, u32),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
    /// A Unicode property escape `\p{...}` / `\P{...}`, resolved to code-point
    /// ranges at parse time. `negated` is true for `\P`.
    Unicode {
        ranges: std::rc::Rc<Vec<(u32, u32)>>,
        negated: bool,
    },
}

// =========================================================================
// Parser
// =========================================================================

/// One in-flight disjunction, used to enforce the ES2025 duplicate-named-group
/// rule: two groups may share a name only if some enclosing disjunction puts
/// them in *different* alternatives (so they can never both participate).
///
/// `current` accumulates the names declared so far in the alternative being
/// parsed; a name already there is a same-alternative duplicate (a
/// SyntaxError). `seen` unions the names of the alternatives already finished,
/// and is what the disjunction contributes to its own enclosing alternative
/// once it closes.
#[derive(Default)]
struct AltScope {
    current: Vec<String>,
    seen: Vec<String>,
}

struct Parser<'a> {
    src: &'a [char],
    pos: usize,
    group_count: usize,
    /// `(name, group_index)` for each named capture group, in declaration
    /// order. A name may repeat when its groups are in disjoint alternatives.
    group_names: Vec<(String, usize)>,
    /// Stack of enclosing disjunctions; the innermost frame tracks the names
    /// declared in the alternative currently being parsed.
    alt_scopes: Vec<AltScope>,
    /// Named backreferences `\k<name>` whose target may appear later in the
    /// pattern; resolved after the full parse.
    pending_named_backrefs: Vec<(String, usize)>, // (name, AST Backref placeholder slot id)
    /// Backing store for the placeholder backref targets recorded above; index
    /// into this vec is the placeholder id, value is the list of group indices
    /// declaring that name (empty until resolved, which makes the backref match
    /// the empty string).
    named_backref_targets: Vec<Vec<usize>>,
    /// Whether the `u`/`v` flag is set (affects `\p`, strict escapes).
    unicode: bool,
    /// The pattern contains a named capture group (`(?<name>`), prescanned:
    /// Annex B parses `\k` as a named backreference only then (or in unicode
    /// mode); otherwise it is an identity escape.
    has_named_groups: bool,
}

impl<'a> Parser<'a> {
    fn new(src: &'a [char], unicode: bool) -> Parser<'a> {
        // Prescan for `(?<` not followed by `=`/`!` (those are lookbehinds).
        let has_named_groups = src
            .windows(3)
            .enumerate()
            .any(|(i, w)| w == ['(', '?', '<'] && !matches!(src.get(i + 3), Some('=') | Some('!')));
        Parser {
            src,
            pos: 0,
            group_count: 0,
            group_names: Vec::new(),
            alt_scopes: Vec::new(),
            pending_named_backrefs: Vec::new(),
            named_backref_targets: Vec::new(),
            unicode,
            has_named_groups,
        }
    }

    /// Record a capture-group name in the alternative being parsed, rejecting a
    /// name that could participate alongside an identical one already declared.
    fn declare_group_name(&mut self, name: &str) -> Result<(), String> {
        if let Some(scope) = self.alt_scopes.last_mut() {
            if scope.current.iter().any(|n| n == name) {
                return Err(format!("Duplicate capture group name '{name}'"));
            }
            scope.current.push(name.to_string());
        }
        Ok(())
    }

    /// Close the alternative just parsed: its names fold into the disjunction's
    /// union, and the next alternative starts from a clean slate (which is what
    /// makes `(?<x>a)|(?<x>b)` legal).
    fn end_alternative(&mut self) {
        if let Some(scope) = self.alt_scopes.last_mut() {
            for name in scope.current.drain(..) {
                if !scope.seen.contains(&name) {
                    scope.seen.push(name);
                }
            }
        }
    }

    /// Close a disjunction: every name it can declare becomes a name of the
    /// enclosing alternative (groups outside the disjunction might participate
    /// alongside any of them, so a clash there is a SyntaxError).
    fn pop_alt_scope(&mut self) -> Result<(), String> {
        let Some(scope) = self.alt_scopes.pop() else {
            return Ok(());
        };
        for name in scope.seen {
            self.declare_group_name(&name)?;
        }
        Ok(())
    }

    fn peek(&self) -> Option<char> {
        self.src.get(self.pos).copied()
    }
    fn peek_at(&self, n: usize) -> Option<char> {
        self.src.get(self.pos + n).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.src.get(self.pos).copied();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Top level: an alternation.
    fn parse(&mut self) -> Result<Node, String> {
        let mut node = self.parse_alternation()?;
        if self.pos != self.src.len() {
            return Err(format!(
                "Unexpected token in regular expression at position {}",
                self.pos
            ));
        }
        // Resolve any named backreferences now that all group names are known.
        // Collect into a local first so we don't hold overlapping field borrows.
        let pending: Vec<(String, usize)> = std::mem::take(&mut self.pending_named_backrefs);
        for (name, slot) in &pending {
            // A duplicated name resolves to *every* group declaring it; the
            // matcher then uses whichever one participated.
            let targets: Vec<usize> = self
                .group_names
                .iter()
                .filter(|(n, _)| n == name)
                .map(|(_, idx)| *idx)
                .collect();
            if targets.is_empty() {
                return Err(format!("Invalid named capture referenced: '{name}'"));
            }
            self.named_backref_targets[*slot] = targets;
        }
        // Rewrite placeholder backrefs (encoded as Backref(usize::MAX - slot))
        // with their resolved group indices.
        if !pending.is_empty() {
            resolve_named_backrefs(&mut node, &self.named_backref_targets);
        }
        // In unicode mode a numeric backreference to a group that does not exist
        // is a SyntaxError (in non-unicode mode it is a legacy octal/identity
        // escape, handled at parse time).
        if self.unicode && has_out_of_range_backref(&node, self.group_count) {
            return Err("Invalid backreference to a non-existent group".to_string());
        }
        Ok(node)
    }

    fn parse_alternation(&mut self) -> Result<Node, String> {
        self.alt_scopes.push(AltScope::default());
        let mut branches = vec![self.parse_concat()?];
        self.end_alternative();
        while self.eat('|') {
            branches.push(self.parse_concat()?);
            self.end_alternative();
        }
        self.pop_alt_scope()?;
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Node::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<Node, String> {
        let mut items = Vec::new();
        loop {
            match self.peek() {
                None | Some('|') | Some(')') => break,
                Some('{') => {
                    // A brace sequence that FORMS a valid quantifier at term
                    // position has nothing to repeat — a SyntaxError in both
                    // modes (Annex B's literal-`{` carve-out excludes it).
                    let save = self.pos;
                    if self.try_parse_brace_quantifier()?.is_some() {
                        return Err("Nothing to repeat".to_string());
                    }
                    self.pos = save;
                }
                _ => {}
            }
            let atom = self.parse_quantified()?;
            items.push(atom);
        }
        if items.is_empty() {
            Ok(Node::Empty)
        } else if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Node::Concat(items))
        }
    }

    fn parse_quantified(&mut self) -> Result<Node, String> {
        let atom = self.parse_atom()?;
        // Assertions (anchors, boundaries, lookaround) cannot be quantified in a
        // meaningful way; per spec lookarounds *can* take a quantifier in Annex
        // B, but quantifying a pure assertion is harmless here, so we allow it
        // uniformly except we never reach this for `^`/`$` differently.
        let (min, max) = match self.peek() {
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('{') => {
                // Try to parse a {n}/{n,}/{n,m} quantifier; if it doesn't parse
                // as one, treat `{` as a literal in non-unicode mode. In unicode
                // mode a lone `{` is a SyntaxError.
                match self.try_parse_brace_quantifier()? {
                    Some(mm) => mm,
                    None => {
                        if self.unicode {
                            return Err("Incomplete quantifier".to_string());
                        }
                        return Ok(atom);
                    }
                }
            }
            _ => return Ok(atom),
        };
        // In unicode mode, anchors/boundaries/lookaround cannot be quantified.
        if self.unicode && is_assertion(&atom) {
            return Err("Invalid quantifier on assertion".to_string());
        }
        // A LOOKBEHIND can never be quantified (Annex B's quantifiable
        // assertions cover lookahead only).
        if matches!(&atom, Node::Look { behind: true, .. }) {
            return Err("Invalid quantifier on lookbehind assertion".to_string());
        }
        let greedy = !self.eat('?');
        let body_caps = capture_range(&atom);
        Ok(Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
            body_caps,
        })
    }

    /// Parse `{n}`, `{n,}`, `{n,m}` starting at a `{`. Returns `None` (without
    /// consuming) if the braces don't form a valid quantifier. Returns `Err`
    /// when the bounds are present but out of order (`{2,1}`).
    fn try_parse_brace_quantifier(&mut self) -> Result<Option<(usize, Option<usize>)>, String> {
        let save = self.pos;
        // consume '{'
        self.pos += 1;
        let min = match self.parse_decimal() {
            Some(n) => n,
            None => {
                self.pos = save;
                return Ok(None);
            }
        };
        let max;
        if self.eat(',') {
            if self.peek() == Some('}') {
                max = None;
            } else {
                match self.parse_decimal() {
                    Some(n) => max = Some(n),
                    None => {
                        self.pos = save;
                        return Ok(None);
                    }
                }
            }
        } else {
            max = Some(min);
        }
        if !self.eat('}') {
            self.pos = save;
            return Ok(None);
        }
        if let Some(m) = max {
            if m < min {
                return Err("numbers out of order in {} quantifier".to_string());
            }
        }
        Ok(Some((min, max)))
    }

    fn parse_decimal(&mut self) -> Option<usize> {
        let start = self.pos;
        let mut n: usize = 0;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                n = n
                    .saturating_mul(10)
                    .saturating_add((c as u8 - b'0') as usize);
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            None
        } else {
            Some(n)
        }
    }

    fn parse_atom(&mut self) -> Result<Node, String> {
        match self.peek() {
            Some('(') => self.parse_group(),
            Some('[') => self.parse_class(),
            Some('.') => {
                self.pos += 1;
                Ok(Node::AnyChar)
            }
            Some('^') => {
                self.pos += 1;
                Ok(Node::Start)
            }
            Some('$') => {
                self.pos += 1;
                Ok(Node::End)
            }
            Some('\\') => self.parse_escape(),
            Some(c @ ('*' | '+' | '?')) => Err(format!("Nothing to repeat before '{c}'")),
            // In unicode mode, `{`, `}`, and `]` are only valid in their
            // structural roles; a bare one here is a SyntaxError (in non-unicode
            // mode they are accepted as literal PatternCharacters).
            Some(c @ ('}' | ']' | '{')) if self.unicode => {
                Err(format!("Lone '{c}' is not allowed in unicode mode"))
            }
            Some(c) => {
                self.pos += 1;
                Ok(Node::Char(c as u32))
            }
            None => Ok(Node::Empty),
        }
    }

    fn parse_group(&mut self) -> Result<Node, String> {
        // consume '('
        self.pos += 1;
        let mut capturing = true;
        let mut lookaround: Option<(bool, bool)> = None; // (behind, negative)
        let mut group_name: Option<String> = None;

        if self.peek() == Some('?') {
            match self.src.get(self.pos + 1).copied() {
                Some(':') => {
                    self.pos += 2;
                    capturing = false;
                }
                Some('=') => {
                    self.pos += 2;
                    lookaround = Some((false, false));
                    capturing = false;
                }
                Some('!') => {
                    self.pos += 2;
                    lookaround = Some((false, true));
                    capturing = false;
                }
                Some('<') => {
                    // Could be lookbehind `(?<=`/`(?<!` or named group `(?<name>`.
                    match self.src.get(self.pos + 2).copied() {
                        Some('=') => {
                            self.pos += 3;
                            lookaround = Some((true, false));
                            capturing = false;
                        }
                        Some('!') => {
                            self.pos += 3;
                            lookaround = Some((true, true));
                            capturing = false;
                        }
                        _ => {
                            // Named capture group: `(?<name>...)`.
                            self.pos += 2; // consume `?<`
                            let name = self.parse_group_name()?;
                            group_name = Some(name);
                            // capturing stays true
                        }
                    }
                }
                _ => return Err("Invalid group".to_string()),
            }
        }

        if let Some((behind, negative)) = lookaround {
            let inner = self.parse_alternation()?;
            if !self.eat(')') {
                return Err("Unterminated group".to_string());
            }
            return Ok(Node::Look {
                behind,
                negative,
                node: Box::new(inner),
            });
        }

        let idx = if capturing {
            self.group_count += 1;
            let i = self.group_count;
            if let Some(name) = group_name {
                self.declare_group_name(&name)?;
                self.group_names.push((name, i));
            }
            Some(i)
        } else {
            None
        };
        let inner = self.parse_alternation()?;
        if !self.eat(')') {
            return Err("Unterminated group".to_string());
        }
        Ok(Node::Group {
            idx,
            node: Box::new(inner),
        })
    }

    /// Parse a group name `name>` (the leading `?<` already consumed). Names are
    /// JS identifier-ish; we accept identifier-start/-continue chars plus `$`
    /// and `_`, terminated by `>`.
    fn parse_group_name(&mut self) -> Result<String, String> {
        let mut name = String::new();
        loop {
            match self.next() {
                None => return Err("Unterminated group name".to_string()),
                Some('>') => break,
                Some(c) => {
                    // RegExpIdentifierName admits `\uXXXX` / `\u{...}` escapes
                    // (a lead+trail escape pair composes an astral code point,
                    // u-flag or not) alongside literal identifier characters.
                    let ch = if c == '\\' {
                        if self.next() != Some('u') {
                            return Err("Invalid character '\\' in group name".to_string());
                        }
                        let cp = self
                            .parse_unicode_escape()
                            .ok_or_else(|| "Invalid unicode escape in group name".to_string())?;
                        let cp = if (0xD800..=0xDBFF).contains(&cp) {
                            // Combine an escaped surrogate pair regardless of
                            // the u flag (RegExpIdentifierCodePoint).
                            let save = self.pos;
                            let mut combined = cp;
                            if self.eat('\\') && self.eat('u') {
                                if let Some(lo) = self.parse_unicode_escape() {
                                    if (0xDC00..=0xDFFF).contains(&lo) {
                                        combined = 0x1_0000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                    }
                                }
                            }
                            if combined == cp {
                                self.pos = save;
                            }
                            combined
                        } else {
                            cp
                        };
                        char::from_u32(cp)
                            .ok_or_else(|| "Invalid code point in group name".to_string())?
                    } else {
                        c
                    };
                    let ok = if name.is_empty() {
                        is_id_start(ch)
                    } else {
                        is_id_continue(ch)
                    };
                    if !ok {
                        return Err(format!("Invalid character '{ch}' in group name"));
                    }
                    name.push(ch);
                }
            }
        }
        if name.is_empty() {
            return Err("Empty capture group name".to_string());
        }
        Ok(name)
    }

    fn parse_class(&mut self) -> Result<Node, String> {
        // consume '['
        self.pos += 1;
        let negated = self.eat('^');
        let mut items: Vec<ClassItem> = Vec::new();
        loop {
            match self.peek() {
                None => return Err("Unterminated character class".to_string()),
                Some(']') => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            let lo = self.parse_class_atom()?;
            // Range?  `a-z` — but only when both ends are plain chars and a `-`
            // is followed by a non-`]` atom.
            if let ClassAtom::Char(lo_c) = lo {
                if self.peek() == Some('-') && self.src.get(self.pos + 1).copied() != Some(']') {
                    // consume '-'
                    self.pos += 1;
                    let hi = self.parse_class_atom()?;
                    match hi {
                        ClassAtom::Char(hi_c) => {
                            if lo_c > hi_c {
                                return Err("Range out of order in character class".to_string());
                            }
                            items.push(ClassItem::Range(lo_c, hi_c));
                            continue;
                        }
                        ClassAtom::Class(item) => {
                            // `[a-\d]`: a class escape cannot bound a range.
                            // Under the u/v flags that is a SyntaxError; the
                            // legacy (Annex B) behavior treats '-' literally.
                            if self.unicode {
                                return Err(
                                    "Invalid character class range (a class escape cannot \
                                     be a range bound)"
                                        .to_string(),
                                );
                            }
                            items.push(ClassItem::Char(lo_c));
                            items.push(ClassItem::Char('-' as u32));
                            items.push(item);
                            continue;
                        }
                    }
                }
            }
            // `[\d-z]`: a class escape on the LEFT of a range is likewise a
            // SyntaxError under u/v (legacy treats the '-' literally).
            if let ClassAtom::Class(_) = &lo {
                if self.unicode
                    && self.peek() == Some('-')
                    && self.src.get(self.pos + 1).copied() != Some(']')
                {
                    return Err(
                        "Invalid character class range (a class escape cannot be a range bound)"
                            .to_string(),
                    );
                }
            }
            match lo {
                ClassAtom::Char(c) => items.push(ClassItem::Char(c)),
                ClassAtom::Class(item) => items.push(item),
            }
        }
        Ok(Node::Class { negated, items })
    }

    fn parse_class_atom(&mut self) -> Result<ClassAtom, String> {
        match self.next() {
            None => Err("Unterminated character class".to_string()),
            Some('\\') => self.parse_class_escape(),
            Some(c) => Ok(ClassAtom::Char(c as u32)),
        }
    }

    /// Parse the `{...}` body of a `\p`/`\P` escape (the `p`/`P` is already
    /// consumed) and resolve it to code-point ranges. The `u`/`v` flag must be
    /// set (callers gate on `self.unicode`).
    fn parse_unicode_property(&mut self) -> Result<std::rc::Rc<Vec<(u32, u32)>>, String> {
        if self.peek() != Some('{') {
            return Err("Invalid property escape: expected '{' after \\p".to_string());
        }
        self.pos += 1; // consume '{'
        let mut name = String::new();
        loop {
            match self.peek() {
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                Some(ch) => {
                    name.push(ch);
                    self.pos += 1;
                }
                None => return Err("Unterminated \\p{...} property escape".to_string()),
            }
        }
        resolve_unicode_property(&name)
    }

    fn parse_class_escape(&mut self) -> Result<ClassAtom, String> {
        match self.peek() {
            None => Err("Trailing backslash in character class".to_string()),
            Some(c) => Ok(match c {
                'd' => {
                    self.pos += 1;
                    ClassAtom::Class(ClassItem::Digit)
                }
                'D' => {
                    self.pos += 1;
                    ClassAtom::Class(ClassItem::NotDigit)
                }
                'w' => {
                    self.pos += 1;
                    ClassAtom::Class(ClassItem::Word)
                }
                'W' => {
                    self.pos += 1;
                    ClassAtom::Class(ClassItem::NotWord)
                }
                's' => {
                    self.pos += 1;
                    ClassAtom::Class(ClassItem::Space)
                }
                'S' => {
                    self.pos += 1;
                    ClassAtom::Class(ClassItem::NotSpace)
                }
                'p' | 'P' => {
                    // `\p{...}`/`\P{...}` Unicode property escape inside a class.
                    self.pos += 1; // consume 'p'/'P'
                    if self.unicode {
                        let negated = c == 'P';
                        let ranges = self.parse_unicode_property()?;
                        ClassAtom::Class(ClassItem::Unicode { ranges, negated })
                    } else {
                        ClassAtom::Char(c as u32)
                    }
                }
                'n' => {
                    self.pos += 1;
                    ClassAtom::Char('\n' as u32)
                }
                't' => {
                    self.pos += 1;
                    ClassAtom::Char('\t' as u32)
                }
                'r' => {
                    self.pos += 1;
                    ClassAtom::Char('\r' as u32)
                }
                'f' => {
                    self.pos += 1;
                    ClassAtom::Char('\u{000C}' as u32)
                }
                'v' => {
                    self.pos += 1;
                    ClassAtom::Char('\u{000B}' as u32)
                }
                'b' => {
                    self.pos += 1;
                    ClassAtom::Char('\u{0008}' as u32) // \b is backspace inside a class
                }
                'c' => {
                    // \cX control escape; if not a valid control letter, the
                    // lone `\c` is an Annex B identity-ish escape — but a
                    // SyntaxError in unicode mode.
                    self.pos += 1;
                    match self.peek() {
                        Some(ch) if ch.is_ascii_alphabetic() => {
                            self.pos += 1;
                            ClassAtom::Char(((ch as u8) & 0x1f) as u32)
                        }
                        _ if self.unicode => {
                            return Err("Invalid class escape '\\c' in unicode mode".to_string())
                        }
                        _ => ClassAtom::Char('\\' as u32),
                    }
                }
                'x' => {
                    self.pos += 1;
                    match self.parse_hex(2) {
                        Some(ch) => ClassAtom::Char(ch),
                        None if self.unicode => {
                            return Err("Invalid class escape '\\x' in unicode mode".to_string())
                        }
                        None => ClassAtom::Char('x' as u32),
                    }
                }
                'u' => {
                    self.pos += 1;
                    match self.parse_unicode_escape() {
                        Some(ch) => ClassAtom::Char(self.combine_surrogate(ch)),
                        None if self.unicode => {
                            return Err("Invalid class escape '\\u' in unicode mode".to_string())
                        }
                        None => ClassAtom::Char('u' as u32),
                    }
                }
                '0'..='7' => {
                    // Octal escape inside a class (Annex B); in unicode mode
                    // only `\0` NOT followed by a digit (NUL) is legal.
                    if self.unicode {
                        let is_lone_zero =
                            c == '0' && !matches!(self.peek_at(1), Some(d) if d.is_ascii_digit());
                        if !is_lone_zero {
                            return Err("Invalid octal class escape in unicode mode".to_string());
                        }
                        self.pos += 1; // consume the '0'
                        ClassAtom::Char(0)
                    } else {
                        ClassAtom::Char(self.parse_octal_escape())
                    }
                }
                _ => {
                    let other = self.next().unwrap();
                    // In unicode mode only SyntaxCharacters, `/`, `-`, and `b`
                    // (handled above) may be identity-escaped in a class.
                    if self.unicode && !is_syntax_char(other) && other != '/' && other != '-' {
                        return Err(format!(
                            "Invalid identity escape '\\{other}' in unicode-mode class"
                        ));
                    }
                    ClassAtom::Char(other as u32)
                }
            }),
        }
    }

    fn parse_escape(&mut self) -> Result<Node, String> {
        // consume '\\'
        self.pos += 1;
        let c = match self.peek() {
            Some(c) => c,
            None => return Err("Trailing backslash in regular expression".to_string()),
        };
        Ok(match c {
            'd' => {
                self.pos += 1;
                Node::Class {
                    negated: false,
                    items: vec![ClassItem::Digit],
                }
            }
            'D' => {
                self.pos += 1;
                Node::Class {
                    negated: false,
                    items: vec![ClassItem::NotDigit],
                }
            }
            'w' => {
                self.pos += 1;
                Node::Class {
                    negated: false,
                    items: vec![ClassItem::Word],
                }
            }
            'W' => {
                self.pos += 1;
                Node::Class {
                    negated: false,
                    items: vec![ClassItem::NotWord],
                }
            }
            's' => {
                self.pos += 1;
                Node::Class {
                    negated: false,
                    items: vec![ClassItem::Space],
                }
            }
            'S' => {
                self.pos += 1;
                Node::Class {
                    negated: false,
                    items: vec![ClassItem::NotSpace],
                }
            }
            'b' => {
                self.pos += 1;
                Node::WordBoundary(true)
            }
            'B' => {
                self.pos += 1;
                Node::WordBoundary(false)
            }
            'n' => {
                self.pos += 1;
                Node::Char('\n' as u32)
            }
            't' => {
                self.pos += 1;
                Node::Char('\t' as u32)
            }
            'r' => {
                self.pos += 1;
                Node::Char('\r' as u32)
            }
            'f' => {
                self.pos += 1;
                Node::Char('\u{000C}' as u32)
            }
            'v' => {
                self.pos += 1;
                Node::Char('\u{000B}' as u32)
            }
            'c' => {
                // \cX control escape; if not a valid control letter, treat the
                // backslash literally (Annex B leniency: `\c` -> '\'). In unicode
                // mode an incomplete `\c` is a SyntaxError.
                self.pos += 1;
                match self.peek() {
                    Some(ch) if ch.is_ascii_alphabetic() => {
                        self.pos += 1;
                        Node::Char(((ch as u8) & 0x1f) as u32)
                    }
                    _ if self.unicode => return Err("Invalid \\c escape".to_string()),
                    _ => Node::Char('\\' as u32),
                }
            }
            'x' => {
                self.pos += 1;
                match self.parse_hex(2) {
                    Some(ch) => Node::Char(ch),
                    None if self.unicode => return Err("Invalid \\x escape".to_string()),
                    None => Node::Char('x' as u32),
                }
            }
            'u' => {
                self.pos += 1;
                match self.parse_unicode_escape() {
                    Some(ch) => Node::Char(self.combine_surrogate(ch)),
                    None if self.unicode => return Err("Invalid \\u escape".to_string()),
                    None => Node::Char('u' as u32),
                }
            }
            'k' => {
                // Named backreference `\k<name>`. Per Annex B, `\k` is only a
                // named backreference when the pattern is in unicode mode or
                // contains at least one named capture group; otherwise it is
                // an identity escape for the letter `k` (so `/\k<x>/` matches
                // the literal text "k<x>").
                self.pos += 1;
                if !self.unicode && !self.has_named_groups {
                    return Ok(Node::Char('k' as u32));
                }
                if self.peek() != Some('<') {
                    // With named groups present (or in unicode mode), a bare
                    // `\k` is a SyntaxError — it must be `\k<name>`.
                    return Err("Invalid \\k escape".to_string());
                }
                self.pos += 1; // consume '<'
                let name = self.parse_group_name()?;
                // Record a placeholder; resolve after the whole pattern parses.
                let slot = self.named_backref_targets.len();
                self.named_backref_targets.push(Vec::new());
                self.pending_named_backrefs.push((name, slot));
                Node::Backref(named_backref_placeholder(slot))
            }
            'p' | 'P' => {
                // In Unicode mode `\p{...}`/`\P{...}` are property escapes resolved
                // against the Unicode tables. Without the `u`/`v` flag, `\p` is an
                // identity escape for the letter itself (Annex B).
                self.pos += 1; // consume 'p'/'P'
                if self.unicode {
                    let negated = c == 'P';
                    let ranges = self.parse_unicode_property()?;
                    Node::Class {
                        negated: false,
                        items: vec![ClassItem::Unicode { ranges, negated }],
                    }
                } else {
                    Node::Char(c as u32)
                }
            }
            '0' => {
                // `\0` is NUL unless followed by a digit, in which case it is an
                // octal escape (Annex B). In unicode mode octal escapes are
                // forbidden: `\0` followed by a digit is a SyntaxError.
                if self.unicode
                    && matches!(self.src.get(self.pos + 1), Some(d) if d.is_ascii_digit())
                {
                    return Err("Invalid octal escape in unicode mode".to_string());
                }
                Node::Char(self.parse_octal_escape())
            }
            '1'..='9' => {
                // Backreference. Consume the full decimal run. Clamp to a safe
                // ceiling well below the placeholder space used by named
                // backrefs (a backref that exceeds the group count never
                // participates anyway, so the exact value past the cap is moot).
                self.pos += 1;
                let mut n = (c as u8 - b'0') as usize;
                while let Some(c2) = self.peek() {
                    if c2.is_ascii_digit() {
                        n = n
                            .saturating_mul(10)
                            .saturating_add((c2 as u8 - b'0') as usize)
                            .min(BACKREF_CAP);
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Node::Backref(n)
            }
            other => {
                // Identity escape: `\.` -> '.', `\/` -> '/', etc. In unicode mode
                // only SyntaxCharacters (and `/`) may be escaped this way; any
                // other identity escape is a SyntaxError.
                if self.unicode && !is_syntax_char(other) && other != '/' {
                    return Err(format!(
                        "Invalid identity escape '\\{other}' in unicode mode"
                    ));
                }
                self.pos += 1;
                Node::Char(other as u32)
            }
        })
    }

    /// Parse a (possibly multi-digit) octal escape. The caller has positioned us
    /// at the first octal digit. Consumes 1..=3 octal digits with value <= 0o377.
    fn parse_octal_escape(&mut self) -> u32 {
        let mut v: u32 = 0;
        let mut count = 0;
        while count < 3 {
            match self.peek() {
                Some(c) if ('0'..='7').contains(&c) => {
                    let d = (c as u8 - b'0') as u32;
                    let next = v * 8 + d;
                    if next > 0o377 {
                        break;
                    }
                    v = next;
                    self.pos += 1;
                    count += 1;
                }
                _ => break,
            }
        }
        v
    }

    /// Parse `count` hex digits as a code point. Returns the raw value (a 4-digit
    /// `\uHHHH` is a single UTF-16 code unit, so surrogate values are kept, not
    /// rejected — that is what makes a lone-surrogate pattern atom possible).
    fn parse_hex(&mut self, count: usize) -> Option<u32> {
        let save = self.pos;
        let mut v: u32 = 0;
        for _ in 0..count {
            let c = match self.peek() {
                Some(c) => c,
                None => {
                    self.pos = save;
                    return None;
                }
            };
            let d = match c.to_digit(16) {
                Some(d) => d,
                None => {
                    self.pos = save;
                    return None;
                }
            };
            v = v * 16 + d;
            self.pos += 1;
        }
        Some(v)
    }

    fn parse_unicode_escape(&mut self) -> Option<u32> {
        if self.peek() == Some('{') {
            let save = self.pos;
            self.pos += 1;
            let mut v: u32 = 0;
            let mut any = false;
            while let Some(c) = self.peek() {
                if let Some(d) = c.to_digit(16) {
                    v = v.saturating_mul(16).saturating_add(d);
                    self.pos += 1;
                    any = true;
                } else {
                    break;
                }
            }
            // `\u{...}` admits any code point up to 0x10FFFF (surrogates allowed);
            // beyond that is invalid.
            if !any || v > 0x10_FFFF || !self.eat('}') {
                self.pos = save;
                return None;
            }
            Some(v)
        } else {
            self.parse_hex(4)
        }
    }

    /// In unicode mode, if `hi` is a high surrogate immediately followed by a
    /// `\uHHHH` low-surrogate escape, consume that escape and combine the two
    /// into a single astral code point (per the unicode-mode
    /// `RegExpUnicodeEscapeSequence` grammar, so `/😀/u` matches "😀").
    /// Otherwise returns `hi` unchanged.
    fn combine_surrogate(&mut self, hi: u32) -> u32 {
        if self.unicode && (0xD800..=0xDBFF).contains(&hi) {
            let save = self.pos;
            if self.eat('\\') && self.eat('u') {
                if let Some(lo) = self.parse_unicode_escape() {
                    if (0xDC00..=0xDFFF).contains(&lo) {
                        return 0x1_0000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                    }
                }
            }
            self.pos = save;
        }
        hi
    }
}

/// Decimal backreferences are clamped to this ceiling so they can never enter
/// the high half of the index space reserved for named-backref placeholders.
const BACKREF_CAP: usize = 1_000_000_000;

/// Named backreferences are stored as `Backref` nodes carrying a sentinel index
/// that encodes a placeholder slot. We pick a high value unlikely to collide
/// with a real group index; resolution rewrites them in place.
fn named_backref_placeholder(slot: usize) -> usize {
    usize::MAX - slot
}

fn is_named_backref_placeholder(idx: usize) -> Option<usize> {
    // Reserve the top portion of the index space for placeholders. Real group
    // counts are bounded by pattern length and never approach usize::MAX/2.
    if idx > usize::MAX / 2 {
        Some(usize::MAX - idx)
    } else {
        None
    }
}

/// Rewrite placeholder named-backref nodes with their resolved group indices.
/// A name declared once collapses to a plain [`Node::Backref`]; a duplicated
/// name keeps the whole candidate list in a [`Node::BackrefMulti`].
fn resolve_named_backrefs(node: &mut Node, targets: &[Vec<usize>]) {
    match node {
        Node::Backref(i) => {
            if let Some(slot) = is_named_backref_placeholder(*i) {
                match targets.get(slot).map(|t| t.as_slice()) {
                    // Unresolved: slot 0 is the whole match, which is still
                    // unset while matching, so the backref matches the empty
                    // string.
                    None | Some([]) => *i = 0,
                    Some([single]) => *i = *single,
                    Some(many) => *node = Node::BackrefMulti(std::rc::Rc::new(many.to_vec())),
                }
            }
        }
        Node::Group { node, .. } | Node::Look { node, .. } => resolve_named_backrefs(node, targets),
        Node::Repeat { node, .. } => resolve_named_backrefs(node, targets),
        Node::Alt(branches) | Node::Concat(branches) => {
            for b in branches {
                resolve_named_backrefs(b, targets);
            }
        }
        _ => {}
    }
}

enum ClassAtom {
    Char(u32),
    Class(ClassItem),
}

fn is_id_start(c: char) -> bool {
    c == '$' || c == '_' || c.is_alphabetic()
}

fn is_id_continue(c: char) -> bool {
    c == '$' || c == '_' || c.is_alphanumeric() || c == '\u{200C}' || c == '\u{200D}'
}

/// The inclusive range of capture-group indices declared inside `node`, or
/// `None` when it declares none. Indices are handed out in source order, so the
/// groups within any subtree form a contiguous range — which is exactly the
/// span RepeatMatcher resets per iteration.
fn capture_range(node: &Node) -> Option<(usize, usize)> {
    fn walk(node: &Node, lo: &mut usize, hi: &mut usize) {
        match node {
            Node::Group { idx, node } => {
                if let Some(i) = idx {
                    *lo = (*lo).min(*i);
                    *hi = (*hi).max(*i);
                }
                walk(node, lo, hi);
            }
            Node::Look { node, .. } | Node::Repeat { node, .. } => walk(node, lo, hi),
            Node::Alt(items) | Node::Concat(items) => {
                for n in items {
                    walk(n, lo, hi);
                }
            }
            _ => {}
        }
    }
    let (mut lo, mut hi) = (usize::MAX, 0usize);
    walk(node, &mut lo, &mut hi);
    (lo <= hi).then_some((lo, hi))
}

/// Walk the AST checking for a numeric backreference whose target group index
/// exceeds the total group count (a SyntaxError in unicode mode).
fn has_out_of_range_backref(node: &Node, group_count: usize) -> bool {
    match node {
        Node::Backref(n) => *n > group_count,
        Node::Group { node, .. } | Node::Look { node, .. } | Node::Repeat { node, .. } => {
            has_out_of_range_backref(node, group_count)
        }
        Node::Alt(items) | Node::Concat(items) => items
            .iter()
            .any(|n| has_out_of_range_backref(n, group_count)),
        _ => false,
    }
}

/// True if `node` is an assertion (anchor, word boundary, or lookaround), which
/// cannot be quantified in unicode mode.
fn is_assertion(node: &Node) -> bool {
    matches!(
        node,
        Node::Start | Node::End | Node::WordBoundary(_) | Node::Look { .. }
    )
}

/// The RegExp `SyntaxCharacter` set: characters that may follow `\` as an
/// identity escape in unicode mode.
fn is_syntax_char(c: char) -> bool {
    matches!(
        c,
        '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
    )
}

// =========================================================================
// Compiled regex + matcher
// =========================================================================

struct Regex {
    /// The pattern and flag strings this was compiled from.
    pattern: Box<str>,
    flag_text: Box<str>,
    root: Node,
    flags: Flags,
    group_count: usize,
    /// One entry per distinct capture-group name, in first-declaration order,
    /// listing every group index that declares it (see [`GroupNames`]).
    group_names: GroupNames,
    /// When known, the set of code units a match can begin with, as a bit
    /// per ASCII code unit (see [`first_units`]): a search skips every
    /// position that holds anything else without starting an attempt there.
    first: Option<u128>,
}

/// The code units a match of `node` can begin with, when every match begins
/// with one ASCII code unit out of a fixed set: bit `u` is set for unit `u`.
/// `None` when that cannot be said — the node can match the empty string or
/// assert without consuming, or can begin with a unit outside ASCII.
///
/// Only for a pattern without the `i`, `u` and `v` flags, where a literal
/// and a class item match exactly the code unit they name.
fn first_units(node: &Node) -> Option<u128> {
    fn range(lo: u32, hi: u32) -> Option<u128> {
        if hi >= 128 {
            return None;
        }
        Some((lo..=hi).fold(0, |set, c| set | 1u128 << c))
    }
    match node {
        Node::Char(c) => range(*c, *c),
        Node::Class {
            negated: false,
            items,
        } => {
            let mut set = 0u128;
            for item in items {
                set |= match item {
                    ClassItem::Char(c) => range(*c, *c)?,
                    ClassItem::Range(lo, hi) => range(*lo, *hi)?,
                    ClassItem::Digit => range('0' as u32, '9' as u32)?,
                    _ => return None,
                };
            }
            Some(set)
        }
        Node::Group { node, .. } => first_units(node),
        Node::Concat(nodes) => first_units(nodes.first()?),
        Node::Alt(nodes) if !nodes.is_empty() => {
            let mut set = 0u128;
            for n in nodes {
                set |= first_units(n)?;
            }
            Some(set)
        }
        Node::Repeat { node, min, .. } if *min >= 1 => first_units(node),
        _ => None,
    }
}

/// Mutable capture state during a match attempt. `slots[i]` holds the span for
/// group `i` (group 0 reserved for the whole match, filled by the caller).
type Caps = Vec<Option<(usize, usize)>>;

impl Regex {
    fn compile(pattern: &str, flags: &str) -> Result<Regex, String> {
        let flag_text = flags;
        let flags = Flags::parse(flags)?;
        let chars: Vec<char> = pattern.chars().collect();
        let mut parser = Parser::new(&chars, flags.unicode);
        let root = parser.parse()?;
        // Collapse the flat declaration list into one entry per name, keeping
        // first-declaration order (the enumeration order of `groups`).
        let mut group_names: GroupNames = Vec::new();
        for (name, idx) in parser.group_names {
            match group_names.iter_mut().find(|(n, _)| *n == name) {
                Some((_, idxs)) => idxs.push(idx),
                None => group_names.push((name, vec![idx])),
            }
        }
        Ok(Regex {
            pattern: pattern.into(),
            flag_text: flag_text.into(),
            first: if flags.ignore_case || flags.unicode {
                None
            } else {
                first_units(&root)
            },
            root,
            flags,
            group_count: parser.group_count,
            group_names,
        })
    }

    fn exec(&self, input: &[u16], start: usize) -> Result<Option<ReMatch>, BudgetExceeded> {
        let mut at = start.min(input.len() + 1);
        // One shared step budget across the whole search bounds catastrophic
        // backtracking (e.g. /(a*)*b/ on a long non-matching input).
        let stack_base = &at as *const _ as usize;
        let ctx = MatchCtx {
            input,
            flags: self.flags,
            steps: std::cell::Cell::new(0),
            stack_base,
            exhausted: std::cell::Cell::new(false),
        };
        // One capture buffer for the whole search, cleared per start
        // position (a failed attempt may leave captures behind).
        // Made at the first attempt: a search the first-unit scan ends
        // early allocates nothing.
        let mut caps: Caps = Vec::new();
        // A search (not a sticky match, which is tried at `start` only)
        // for a pattern whose matches all begin with one of a known set of
        // ASCII code units starts attempts only where one of them is.
        let first = if self.flags.sticky { None } else { self.first };
        loop {
            if let Some(first) = first {
                let rest = input.get(at..).unwrap_or(&[]);
                match rest.iter().position(|&u| u < 128 && first >> u & 1 != 0) {
                    Some(skip) => at += skip,
                    // No match needs fewer than one code unit.
                    None => return Ok(None),
                }
            }
            if at > input.len() {
                return Ok(None);
            }
            if caps.is_empty() {
                caps = vec![None; self.group_count + 1];
            } else {
                caps.fill(None);
            }
            let attempt = ctx.match_node(&self.root, at, &mut caps, &|pos, _caps| Some(pos));
            // A blown budget poisons the whole attempt, whichever way it came
            // out: a `None` may be a match we never got to, and a `Some` may
            // have been fabricated by a budget-starved negative lookaround
            // (its inner failure is indistinguishable from a real non-match).
            // The only sound answer is a catchable error.
            if ctx.exhausted.get() {
                return Err(BudgetExceeded);
            }
            if let Some(end) = attempt {
                caps[0] = Some((at, end));
                return Ok(Some(ReMatch {
                    start: at,
                    end,
                    groups: caps,
                }));
            }
            if self.flags.sticky {
                return Ok(None);
            }
            // Advance the search start by a whole code point. In unicode mode
            // this steps over a surrogate pair so the scan never starts
            // mid-pair (e.g. `/[^💚]/u` must not match the trailing low
            // surrogate of "💚"); otherwise it is one code unit.
            at += ctx.code_point_at(at).map_or(1, |(_, w)| w);
        }
    }
}

/// Backtracking-step ceiling per `exec` call. Bounds pathological patterns
/// (which now surface as a catchable [`BudgetExceeded`] error rather than a
/// silent wrong "no match").
const REGEX_STEP_LIMIT: u64 = 10_000_000;

/// Ceiling on native-stack bytes the CPS backtracker may consume below its
/// `exec` entry point, measured by address-of-local (the V8 technique). The
/// backtracker recurses once per pending continuation, so without this guard
/// a large input under a non-simple quantifier overflows the native stack — a
/// process abort with no catchable error. Measuring bytes (not recursion
/// depth) self-calibrates across debug/release frame sizes. Kept well under
/// the 2 MiB default test-thread stack, leaving headroom for the caller's own
/// frames; exceeding it reports [`BudgetExceeded`] like the step ceiling.
const REGEX_STACK_LIMIT_BYTES: usize = 512 * 1024;

struct MatchCtx<'a> {
    /// The subject as UTF-16 code units. All match positions and reported
    /// capture spans are code-unit offsets into this slice. Patterns are still
    /// scalar (`char`) — a code unit is widened to `u32` for comparison — so a
    /// lone surrogate in the *subject* is matchable; lone-surrogate *patterns*
    /// are a later step.
    input: &'a [u16],
    flags: Flags,
    steps: std::cell::Cell<u64>,
    /// Address of a stack local at `exec` entry; `match_node` compares it
    /// against its own locals to bound native-stack consumption.
    stack_base: usize,
    /// Latched when either budget trips: from that point every `match_node`
    /// call fails fast, unwinding the whole attempt, and `exec` reports
    /// [`BudgetExceeded`] instead of trusting the unwound result.
    exhausted: std::cell::Cell<bool>,
}

impl MatchCtx<'_> {
    /// The code point starting at code-unit `pos` and its width in code units.
    /// In unicode (`u`/`v`) mode a high+low surrogate pair combines into one
    /// astral code point (width 2); otherwise — and for an unpaired surrogate —
    /// each code unit is its own value (width 1). This is the seam that gives
    /// non-unicode mode exact code-unit semantics (lone surrogates matchable)
    /// while unicode mode matches per code point (a pair is one unit, `.` never
    /// splits it).
    #[inline]
    fn code_point_at(&self, pos: usize) -> Option<(u32, usize)> {
        let u = *self.input.get(pos)?;
        if self.flags.unicode && (0xD800..=0xDBFF).contains(&u) {
            if let Some(&lo) = self.input.get(pos + 1) {
                if (0xDC00..=0xDFFF).contains(&lo) {
                    let cp = 0x1_0000 + (((u as u32 - 0xD800) << 10) | (lo as u32 - 0xDC00));
                    return Some((cp, 2));
                }
            }
        }
        Some((u as u32, 1))
    }
}

/// A continuation: given the position reached after this node and the current
/// capture state, attempt to match the remainder and return the final end
/// position on success.
type Cont<'k> = dyn Fn(usize, &mut Caps) -> Option<usize> + 'k;

impl<'a> MatchCtx<'a> {
    fn char_eq(&self, a: u32, b: u32) -> bool {
        if a == b {
            return true;
        }
        if self.flags.ignore_case {
            // Canonicalize via simple case folding (lower/upper). Sufficient for
            // the common ASCII + Latin cases; full Unicode case folding is a
            // long-tail item.
            return fold(a, self.flags.unicode) == fold(b, self.flags.unicode);
        }
        false
    }

    fn match_node(&self, node: &Node, pos: usize, caps: &mut Caps, k: &Cont<'_>) -> Option<usize> {
        let s = self.steps.get();
        let here = &s as *const _ as usize;
        if s >= REGEX_STEP_LIMIT
            || self.stack_base.saturating_sub(here) >= REGEX_STACK_LIMIT_BYTES
            || self.exhausted.get()
        {
            self.exhausted.set(true);
            return None;
        }
        self.steps.set(s + 1);
        self.match_node_inner(node, pos, caps, k)
    }

    fn match_node_inner(
        &self,
        node: &Node,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        match node {
            Node::Empty => k(pos, caps),
            Node::Char(c) => {
                if let Some((cp, w)) = self.code_point_at(pos) {
                    if self.char_eq(cp, *c) {
                        return k(pos + w, caps);
                    }
                }
                None
            }
            Node::AnyChar => {
                if let Some((cp, w)) = self.code_point_at(pos) {
                    if self.flags.dot_all || !is_line_terminator(cp) {
                        return k(pos + w, caps);
                    }
                }
                None
            }
            Node::Class { negated, items } => {
                if let Some((cp, w)) = self.code_point_at(pos) {
                    let matched =
                        class_matches(items, cp, self.flags.ignore_case, self.flags.unicode);
                    if matched != *negated {
                        return k(pos + w, caps);
                    }
                }
                None
            }
            Node::Start => {
                if pos == 0
                    || (self.flags.multiline && is_line_terminator(self.input[pos - 1] as u32))
                {
                    k(pos, caps)
                } else {
                    None
                }
            }
            Node::End => {
                if pos == self.input.len()
                    || (self.flags.multiline && is_line_terminator(self.input[pos] as u32))
                {
                    k(pos, caps)
                } else {
                    None
                }
            }
            Node::WordBoundary(want) => {
                let before = pos > 0 && is_word_char(self.input[pos - 1] as u32);
                let after = pos < self.input.len() && is_word_char(self.input[pos] as u32);
                let boundary = before != after;
                if boundary == *want {
                    k(pos, caps)
                } else {
                    None
                }
            }
            Node::Group { idx, node } => {
                match idx {
                    None => self.match_node(node, pos, caps, k),
                    Some(i) => {
                        let i = *i;
                        let saved = caps[i];
                        let start = pos;
                        // Continuation records the capture span before invoking
                        // the outer continuation, restoring on failure.
                        let inner_k = move |end: usize, caps: &mut Caps| {
                            let prev = caps[i];
                            caps[i] = Some((start, end));
                            match k(end, caps) {
                                Some(r) => Some(r),
                                None => {
                                    caps[i] = prev;
                                    None
                                }
                            }
                        };
                        match self.match_node(node, pos, caps, &inner_k) {
                            Some(r) => Some(r),
                            None => {
                                caps[i] = saved;
                                None
                            }
                        }
                    }
                }
            }
            Node::Look {
                behind,
                negative,
                node,
            } => self.match_look(*behind, *negative, node, pos, caps, k),
            Node::Alt(branches) => {
                for b in branches {
                    if let Some(r) = self.match_node(b, pos, caps, k) {
                        return Some(r);
                    }
                }
                None
            }
            Node::Concat(items) => self.match_seq(items, 0, pos, caps, k),
            Node::Repeat {
                node,
                min,
                max,
                greedy,
                body_caps,
            } => self.match_repeat(node, *min, *max, *greedy, *body_caps, 0, pos, caps, k),
            Node::Backref(i) => {
                let span = if *i < caps.len() { caps[*i] } else { None };
                self.match_backref(span, pos, caps, k)
            }
            Node::BackrefMulti(idxs) => {
                // Duplicate names live in mutually exclusive alternatives, so
                // at most one of the candidates can have participated.
                let span = idxs.iter().find_map(|i| caps.get(*i).copied().flatten());
                self.match_backref(span, pos, caps, k)
            }
        }
    }

    /// Match a backreference to `span` (the referenced group's capture, or
    /// `None` when it did not participate — which matches the empty string).
    fn match_backref(
        &self,
        span: Option<(usize, usize)>,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        let Some((s, e)) = span else {
            return k(pos, caps);
        };
        let len = e - s;
        if pos + len > self.input.len() {
            return None;
        }
        for j in 0..len {
            if !self.char_eq(self.input[pos + j] as u32, self.input[s + j] as u32) {
                return None;
            }
        }
        k(pos + len, caps)
    }

    /// Match a lookaround assertion. Lookahead tries to match `node` starting at
    /// `pos`; lookbehind tries to match `node` over some span ending exactly at
    /// `pos` (scanning candidate start positions). For positive assertions any
    /// captures set inside survive into the continuation; for negative
    /// assertions no captures are kept and success means *no* match was found.
    fn match_look(
        &self,
        behind: bool,
        negative: bool,
        node: &Node,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        // Snapshot so we can roll captures back. Negative assertions must never
        // expose captures; positive assertions must roll back if the outer
        // continuation backtracks through us.
        let snapshot = caps.clone();
        let matched = if !behind {
            // Lookahead: match the sub-pattern at `pos`, ignoring where it ends.
            let stop = |p: usize, _c: &mut Caps| Some(p);
            self.match_node(node, pos, caps, &stop).is_some()
        } else {
            // Lookbehind: match the sub-pattern RIGHT-TO-LEFT ending exactly
            // at `pos` (the spec's direction-back matcher). Any resulting
            // start position succeeds; choice ordering (alternatives,
            // greediness) is made while walking backwards, which is what the
            // lookbehind capture/alternation semantics require.
            let stop = |p: usize, _c: &mut Caps| Some(p);
            self.match_node_back(node, pos, caps, &stop).is_some()
        };

        if negative {
            // Negative assertions discard any captures the sub-pattern touched.
            *caps = snapshot;
            if matched {
                None
            } else {
                k(pos, caps)
            }
        } else if matched {
            match k(pos, caps) {
                Some(r) => Some(r),
                None => {
                    // Backtracked past us: undo the assertion's captures.
                    *caps = snapshot;
                    None
                }
            }
        } else {
            *caps = snapshot;
            None
        }
    }

    fn match_seq(
        &self,
        items: &[Node],
        i: usize,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        if i >= items.len() {
            return k(pos, caps);
        }
        let rest_k = move |p: usize, caps: &mut Caps| self.match_seq(items, i + 1, p, caps, k);
        self.match_node(&items[i], pos, caps, &rest_k)
    }

    // -----------------------------------------------------------------------
    // Backwards matching (lookbehind bodies)
    // -----------------------------------------------------------------------

    /// The code point ENDING at code-unit `pos` (i.e. starting at `pos - w`)
    /// and its width — the mirror of [`MatchCtx::code_point_at`].
    #[inline]
    fn code_point_before(&self, pos: usize) -> Option<(u32, usize)> {
        if pos == 0 {
            return None;
        }
        let u = self.input[pos - 1];
        if self.flags.unicode && (0xDC00..=0xDFFF).contains(&u) && pos >= 2 {
            let hi = self.input[pos - 2];
            if (0xD800..=0xDBFF).contains(&hi) {
                let cp = 0x1_0000 + (((hi as u32 - 0xD800) << 10) | (u as u32 - 0xDC00));
                return Some((cp, 2));
            }
        }
        Some((u as u32, 1))
    }

    /// Match `node` RIGHT-TO-LEFT so that its span ENDS at `pos`; the
    /// continuation receives the span's START. This is the spec's
    /// direction-back matcher: sequence elements run in reverse order while
    /// alternative order and quantifier greediness keep their left-to-right
    /// preference — which is exactly what candidate-start scanning cannot
    /// reproduce and what the lookbehind capture/alternation tests pin.
    fn match_node_back(
        &self,
        node: &Node,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        let s = self.steps.get();
        let here = &s as *const _ as usize;
        if s >= REGEX_STEP_LIMIT
            || self.stack_base.saturating_sub(here) >= REGEX_STACK_LIMIT_BYTES
            || self.exhausted.get()
        {
            self.exhausted.set(true);
            return None;
        }
        self.steps.set(s + 1);
        match node {
            Node::Empty => k(pos, caps),
            Node::Char(c) => {
                if let Some((cp, w)) = self.code_point_before(pos) {
                    if self.char_eq(cp, *c) {
                        return k(pos - w, caps);
                    }
                }
                None
            }
            Node::AnyChar => {
                if let Some((cp, w)) = self.code_point_before(pos) {
                    if self.flags.dot_all || !is_line_terminator(cp) {
                        return k(pos - w, caps);
                    }
                }
                None
            }
            Node::Class { negated, items } => {
                if let Some((cp, w)) = self.code_point_before(pos) {
                    let matched =
                        class_matches(items, cp, self.flags.ignore_case, self.flags.unicode);
                    if matched != *negated {
                        return k(pos - w, caps);
                    }
                }
                None
            }
            // Position assertions are direction-independent.
            Node::Start | Node::End | Node::WordBoundary(_) => {
                let stop = |p: usize, caps: &mut Caps| k(p, caps);
                self.match_node_inner(node, pos, caps, &stop)
            }
            Node::Group { idx, node } => match idx {
                None => self.match_node_back(node, pos, caps, k),
                Some(i) => {
                    let i = *i;
                    let saved = caps[i];
                    let end = pos;
                    let inner_k = move |start: usize, caps: &mut Caps| {
                        let prev = caps[i];
                        caps[i] = Some((start, end));
                        match k(start, caps) {
                            Some(r) => Some(r),
                            None => {
                                caps[i] = prev;
                                None
                            }
                        }
                    };
                    match self.match_node_back(node, pos, caps, &inner_k) {
                        Some(r) => Some(r),
                        None => {
                            caps[i] = saved;
                            None
                        }
                    }
                }
            },
            Node::Look { .. } => {
                // A nested lookaround inside a lookbehind evaluates at the
                // current position and consumes nothing in either direction.
                let stop = |p: usize, caps: &mut Caps| k(p, caps);
                self.match_node_inner(node, pos, caps, &stop)
            }
            Node::Alt(branches) => {
                for b in branches {
                    if let Some(r) = self.match_node_back(b, pos, caps, k) {
                        return Some(r);
                    }
                }
                None
            }
            Node::Concat(items) => self.match_seq_back(items, items.len(), pos, caps, k),
            Node::Repeat {
                node,
                min,
                max,
                greedy,
                body_caps,
            } => self.match_repeat_back(node, *min, *max, *greedy, *body_caps, 0, pos, caps, k),
            Node::Backref(i) => {
                let span = if *i < caps.len() { caps[*i] } else { None };
                self.match_backref_back(span, pos, caps, k)
            }
            Node::BackrefMulti(idxs) => {
                // Duplicate names live in mutually exclusive alternatives, so
                // at most one of the candidates can have participated.
                let span = idxs.iter().find_map(|i| caps.get(*i).copied().flatten());
                self.match_backref_back(span, pos, caps, k)
            }
        }
    }

    /// Backwards [`MatchCtx::match_backref`]: the referenced text must END at
    /// `pos`; the continuation receives its start.
    fn match_backref_back(
        &self,
        span: Option<(usize, usize)>,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        let Some((s, e)) = span else {
            return k(pos, caps);
        };
        let len = e - s;
        if len > pos {
            return None;
        }
        for j in 0..len {
            if !self.char_eq(self.input[pos - len + j] as u32, self.input[s + j] as u32) {
                return None;
            }
        }
        k(pos - len, caps)
    }

    /// Match `items[..i]` right-to-left ending at `pos` (the backwards mirror
    /// of [`MatchCtx::match_seq`]).
    fn match_seq_back(
        &self,
        items: &[Node],
        i: usize,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        if i == 0 {
            return k(pos, caps);
        }
        let rest_k = move |p: usize, caps: &mut Caps| self.match_seq_back(items, i - 1, p, caps, k);
        self.match_node_back(&items[i - 1], pos, caps, &rest_k)
    }

    #[allow(clippy::too_many_arguments)]
    /// The backwards mirror of [`MatchCtx::match_repeat`] (no iterative fast
    /// path; lookbehind bodies are short). RepeatMatcher's capture-clearing
    /// applies here too.
    fn match_repeat_back(
        &self,
        node: &Node,
        min: usize,
        max: Option<usize>,
        greedy: bool,
        body_caps: Option<(usize, usize)>,
        done: usize,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        if done < min {
            let more = move |p: usize, caps: &mut Caps| {
                if p == pos && done >= 1 {
                    return None;
                }
                self.match_repeat_back(node, min, max, greedy, body_caps, done + 1, p, caps, k)
            };
            return self.match_repeat_body_back(node, body_caps, pos, caps, &more);
        }
        let at_max = matches!(max, Some(m) if done >= m);
        if greedy {
            if !at_max {
                let more = move |p: usize, caps: &mut Caps| {
                    if p == pos {
                        return None;
                    }
                    self.match_repeat_back(node, min, max, greedy, body_caps, done + 1, p, caps, k)
                };
                if let Some(r) = self.match_repeat_body_back(node, body_caps, pos, caps, &more) {
                    return Some(r);
                }
            }
            k(pos, caps)
        } else {
            if let Some(r) = k(pos, caps) {
                return Some(r);
            }
            if !at_max {
                let more = move |p: usize, caps: &mut Caps| {
                    if p == pos {
                        return None;
                    }
                    self.match_repeat_back(node, min, max, greedy, body_caps, done + 1, p, caps, k)
                };
                return self.match_repeat_body_back(node, body_caps, pos, caps, &more);
            }
            None
        }
    }

    /// The backwards mirror of [`MatchCtx::match_repeat_body`]: one
    /// repetition attempt with the body's captures cleared first, restored if
    /// the attempt fails.
    fn match_repeat_body_back(
        &self,
        node: &Node,
        body_caps: Option<(usize, usize)>,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        let Some((lo, hi)) = body_caps else {
            return self.match_node_back(node, pos, caps, k);
        };
        let hi = hi.min(caps.len().saturating_sub(1));
        if lo > hi || caps[lo..=hi].iter().all(|c| c.is_none()) {
            return self.match_node_back(node, pos, caps, k);
        }
        const INLINE: usize = 8;
        let n = hi - lo + 1;
        let mut inline = [None; INLINE];
        let mut spill: Vec<Option<(usize, usize)>> = Vec::new();
        if n <= INLINE {
            inline[..n].copy_from_slice(&caps[lo..=hi]);
        } else {
            spill.extend_from_slice(&caps[lo..=hi]);
        }
        let saved: &[Option<(usize, usize)>] = if n <= INLINE { &inline[..n] } else { &spill };
        caps[lo..=hi].fill(None);
        match self.match_node_back(node, pos, caps, k) {
            Some(r) => Some(r),
            None => {
                caps[lo..=hi].copy_from_slice(saved);
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// If `node` matches the single code point at `pos`, the number of code
    /// units it consumes (1, or 2 for an astral pair in unicode mode); else
    /// `None`. `node` must be a simple one-code-point atom with no internal
    /// backtracking (the iterative quantifier fast path).
    fn node_matches_one(&self, node: &Node, pos: usize) -> Option<usize> {
        let (cp, w) = self.code_point_at(pos)?;
        let ok = match node {
            Node::Char(c) => self.char_eq(cp, *c),
            Node::AnyChar => self.flags.dot_all || !is_line_terminator(cp),
            Node::Class { negated, items } => {
                class_matches(items, cp, self.flags.ignore_case, self.flags.unicode) != *negated
            }
            // A group/alternation of one-char atoms: whichever branch matches,
            // it consumes exactly the code point at `pos` (same width), so
            // branch choice cannot affect any later state — deterministic.
            Node::Group { idx: None, node } => return self.node_matches_one(node, pos),
            Node::Alt(bs) => return bs.iter().find_map(|b| self.node_matches_one(b, pos)),
            _ => false,
        };
        ok.then_some(w)
    }

    /// If the whole simple-atom sequence in `node` (see [`repeat_body_atoms`])
    /// matches starting at `pos`, the total code units consumed; else `None`.
    fn seq_matches_at(&self, atoms: &[Node], pos: usize) -> Option<usize> {
        let mut p = pos;
        for a in atoms {
            p += self.node_matches_one(a, p)?;
        }
        Some(p - pos)
    }

    /// Match one iteration of a quantifier body, starting it from a clean set
    /// of captures for the groups the body declares (RepeatMatcher step 4: a
    /// group that matched in an earlier iteration reads as "did not
    /// participate" in this one, which is what makes `/(?:(a)|(b))+/` on "ab"
    /// report `[..., undefined, "b"]`). The saved spans are put back if this
    /// iteration — and everything the continuation tries after it — fails, so
    /// the fall-back-to-fewer-iterations path still sees the earlier captures.
    fn match_repeat_body(
        &self,
        node: &Node,
        body_caps: Option<(usize, usize)>,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        let Some((lo, hi)) = body_caps else {
            return self.match_node(node, pos, caps, k);
        };
        let hi = hi.min(caps.len().saturating_sub(1));
        // Nothing to reset: no groups in range, or none of them participated
        // yet (the usual case on the first iteration).
        if lo > hi || caps[lo..=hi].iter().all(|c| c.is_none()) {
            return self.match_node(node, pos, caps, k);
        }
        // Save the body's slots without touching the heap for the handful of
        // groups a quantifier body normally has — this runs per iteration, in
        // the middle of backtracking.
        const INLINE: usize = 8;
        let n = hi - lo + 1;
        let mut inline = [None; INLINE];
        let mut spill: Vec<Option<(usize, usize)>> = Vec::new();
        if n <= INLINE {
            inline[..n].copy_from_slice(&caps[lo..=hi]);
        } else {
            spill.extend_from_slice(&caps[lo..=hi]);
        }
        let saved: &[Option<(usize, usize)>] = if n <= INLINE { &inline[..n] } else { &spill };
        caps[lo..=hi].fill(None);
        match self.match_node(node, pos, caps, k) {
            Some(r) => Some(r),
            None => {
                caps[lo..=hi].copy_from_slice(saved);
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn match_repeat(
        &self,
        node: &Node,
        min: usize,
        max: Option<usize>,
        greedy: bool,
        body_caps: Option<(usize, usize)>,
        done: usize,
        pos: usize,
        caps: &mut Caps,
        k: &Cont<'_>,
    ) -> Option<usize> {
        // Fast path: a quantifier over a sequence of single-char-consuming
        // atoms (literals, `.`, or character classes — none of which capture or
        // backtrack internally, e.g. `a*`, `(?:ab)+`, `(?:\d\.)+`) is matched
        // in a tight iterative loop instead of the per-repetition CPS recursion
        // below. The recursion both overflows the native stack (now bounded by
        // REGEX_STACK_LIMIT_BYTES) and burns the step budget on large inputs
        // (the property-escape sweeps run `/^\p{...}+$/u` over ~1M chars), so
        // this is what makes those matches feasible at all.
        if let Some(atoms) = repeat_body_atoms(node) {
            let cap = max.unwrap_or(usize::MAX);
            // `bounds[i]` is the code-unit position after `done + i` repetitions.
            // Atoms can consume two code units (an astral pair in unicode mode),
            // so backtracking indexes recorded boundaries rather than `±1`.
            let mut bounds = vec![pos];
            let mut p = pos;
            let mut total = done;
            while total < cap {
                match self.seq_matches_at(atoms, p) {
                    Some(w) => {
                        p += w;
                        total += 1;
                        bounds.push(p);
                    }
                    None => break,
                }
            }
            let floor = min.max(done);
            if total < floor {
                return None;
            }
            if greedy {
                let mut tn = total;
                loop {
                    if let Some(r) = k(bounds[tn - done], caps) {
                        return Some(r);
                    }
                    if tn == floor {
                        return None;
                    }
                    tn -= 1;
                }
            } else {
                let mut tn = floor;
                loop {
                    if let Some(r) = k(bounds[tn - done], caps) {
                        return Some(r);
                    }
                    if tn == total {
                        return None;
                    }
                    tn += 1;
                }
            }
        }
        // Still obligated to match more.
        if done < min {
            let more = move |p: usize, caps: &mut Caps| {
                // Guard against zero-width infinite loops.
                if p == pos && done >= 1 {
                    return None;
                }
                self.match_repeat(node, min, max, greedy, body_caps, done + 1, p, caps, k)
            };
            return self.match_repeat_body(node, body_caps, pos, caps, &more);
        }
        let at_max = matches!(max, Some(m) if done >= m);

        if greedy {
            if !at_max {
                let more = move |p: usize, caps: &mut Caps| {
                    if p == pos {
                        // zero-width iteration: stop expanding to avoid looping.
                        return None;
                    }
                    self.match_repeat(node, min, max, greedy, body_caps, done + 1, p, caps, k)
                };
                if let Some(r) = self.match_repeat_body(node, body_caps, pos, caps, &more) {
                    return Some(r);
                }
            }
            k(pos, caps)
        } else {
            // Lazy: try to stop first.
            if let Some(r) = k(pos, caps) {
                return Some(r);
            }
            if !at_max {
                let more = move |p: usize, caps: &mut Caps| {
                    if p == pos {
                        return None;
                    }
                    self.match_repeat(node, min, max, greedy, body_caps, done + 1, p, caps, k)
                };
                return self.match_repeat_body(node, body_caps, pos, caps, &more);
            }
            None
        }
    }
}

/// A node that consumes exactly one code point with no observable choice
/// points (no captures; any matching alternative consumes the same width), so
/// a `*`/`+`/`{n,m}` over it can be matched iteratively (see `match_repeat`).
fn is_simple_one_char(node: &Node) -> bool {
    match node {
        Node::Char(_) | Node::AnyChar | Node::Class { .. } => true,
        Node::Group { idx: None, node } => is_simple_one_char(node),
        Node::Alt(bs) => !bs.is_empty() && bs.iter().all(is_simple_one_char),
        _ => false,
    }
}

/// If a quantifier body is a (possibly non-capturing-group-wrapped) sequence
/// of simple one-char atoms, return those atoms: each repetition is then fully
/// deterministic (every atom consumes exactly one code point, no captures, no
/// internal choice points), so the quantifier can run iteratively and
/// backtrack by whole repetitions (see `match_repeat`'s fast path).
fn repeat_body_atoms(node: &Node) -> Option<&[Node]> {
    match node {
        Node::Group { idx: None, node } => repeat_body_atoms(node),
        Node::Concat(items) if !items.is_empty() && items.iter().all(is_simple_one_char) => {
            Some(items)
        }
        n if is_simple_one_char(n) => Some(std::slice::from_ref(n)),
        _ => None,
    }
}

fn class_matches(items: &[ClassItem], ch: u32, ignore_case: bool, unicode: bool) -> bool {
    // ASCII case toggles on a code unit (used for letter-range folding).
    let ascii_upper = |c: u32| {
        if (0x61..=0x7a).contains(&c) {
            c - 0x20
        } else {
            c
        }
    };
    let ascii_lower = |c: u32| {
        if (0x41..=0x5a).contains(&c) {
            c + 0x20
        } else {
            c
        }
    };
    let is_ascii_digit = |c: u32| (0x30..=0x39).contains(&c);
    for item in items {
        // Class atoms are code points; compare against the subject value `ch`.
        let hit = match item {
            ClassItem::Char(c) => {
                ch == *c || (ignore_case && fold(ch, unicode) == fold(*c, unicode))
            }
            ClassItem::Range(lo, hi) => {
                let (lo, hi) = (*lo, *hi);
                let in_range = lo <= ch && ch <= hi;
                if in_range {
                    true
                } else if ignore_case {
                    let f = fold(ch, unicode);
                    (lo <= f && f <= hi) || {
                        // Also try folding the bounds for ASCII letter ranges.
                        let u = ascii_upper(ch);
                        let l = ascii_lower(ch);
                        (lo <= u && u <= hi) || (lo <= l && l <= hi)
                    }
                } else {
                    false
                }
            }
            ClassItem::Digit => is_ascii_digit(ch),
            ClassItem::NotDigit => !is_ascii_digit(ch),
            ClassItem::Word => is_word_char(ch),
            ClassItem::NotWord => !is_word_char(ch),
            ClassItem::Space => is_regex_space(ch),
            ClassItem::NotSpace => !is_regex_space(ch),
            ClassItem::Unicode { ranges, negated } => {
                // `ranges` is sorted and non-overlapping (from the generated
                // Unicode 17.0 tables), so a
                // binary search keeps membership O(log n) — important for the
                // `/^\p{...}+$/u`-over-a-huge-string property-escapes tests.
                let inside = ranges
                    .binary_search_by(|(lo, hi)| {
                        if ch < *lo {
                            std::cmp::Ordering::Greater
                        } else if ch > *hi {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    })
                    .is_ok();
                inside != *negated
            }
        };
        if hit {
            return true;
        }
    }
    false
}

/// `Canonicalize(ch)` for case-insensitive matching. A lone surrogate (non-
/// scalar) has no case mapping and folds to itself. Full Unicode case folding is
/// a long-tail item; this approximates with the simple lower/upper mappings.
fn fold(c: u32, unicode: bool) -> u32 {
    let Some(ch) = char::from_u32(c) else {
        return c;
    };
    if unicode {
        // Unicode mode: the spec's Canonicalize is scf() — Unicode simple
        // case folding, exactly (`ΐ` folds to `ΐ`; lowercase alone
        // misses the already-lowercase folds).
        crate::unicode_tables::simple_case_fold(c)
    } else {
        // Legacy mode: uppercase, single code unit only, with the guard that a
        // non-ASCII character must not fold *to* ASCII (so e.g. `K` Kelvin
        // sign does not match `k` without the `u` flag).
        let mut it = ch.to_uppercase();
        match (it.next(), it.next()) {
            (Some(u), None) => {
                let cu = u as u32;
                if cu > 0xFFFF || (c >= 128 && cu < 128) {
                    c
                } else {
                    cu
                }
            }
            _ => c,
        }
    }
}

fn is_word_char(c: u32) -> bool {
    matches!(c, 0x30..=0x39 | 0x41..=0x5a | 0x61..=0x7a | 0x5f)
}

/// Resolve a `\p{...}` property name to code-point ranges via the generated
/// Unicode 17.0 tables. `name` is the brace content: a bare name (a
/// General_Category, Script, or binary property — UTS#18 §1.2: `\p{Letter}`,
/// `\p{L}`, `\p{Greek}`, `\p{White_Space}`) or `Property=Value`
/// (`\p{Script=Latin}`, `\p{gc=Nd}`). Returns an error (→ SyntaxError) for an
/// unknown property, per spec.
fn resolve_unicode_property(name: &str) -> Result<std::rc::Rc<Vec<(u32, u32)>>, String> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;
    // Memoize: each property's range set (a `Vec<(char, char)>` built from the
    // static `&[(u32, u32)]` slice) is built once and shared as an `Rc`. The
    // engine re-parses a regex pattern on every match call, so without this
    // cache a `\p{...}` regex looped over many inputs would rebuild it each time.
    thread_local! {
        static CACHE: RefCell<HashMap<String, Option<Rc<Vec<(u32, u32)>>>>> =
            RefCell::new(HashMap::new());
    }
    let err = || format!("Invalid property name in regular expression: \\p{{{name}}}");
    if let Some(hit) = CACHE.with(|c| c.borrow().get(name).cloned()) {
        return hit.ok_or_else(err);
    }
    let resolved = crate::unicode_tables::lookup(name).map(|ranges| {
        // The generated tables are `u32` ranges and may legitimately include the
        // surrogate block (e.g. `gc=Cs`, `\p{Any}`); keep them as-is so the
        // matcher's code-unit/code-point values can hit them.
        Rc::new(ranges.to_vec())
    });
    CACHE.with(|c| c.borrow_mut().insert(name.to_string(), resolved.clone()));
    resolved.ok_or_else(err)
}

fn is_line_terminator(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

fn is_regex_space(c: u32) -> bool {
    // \s per spec: WhiteSpace + LineTerminator — the enumerated members plus
    // the Zs (space-separator) category, exactly. NOT Rust's White_Space,
    // which also contains U+0085 NEL (a Cc the spec excludes).
    matches!(
        c,
        0x09..=0x0D
            | 0x20
            | 0xA0
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
            | 0xFEFF
    )
}

// =========================================================================
// make_regexp — build the RegExp object the compiler/runtime use
// =========================================================================

/// Hidden, non-enumerable marker key used to brand-check RegExp objects without
/// a dedicated `Internal` slot.
pub const REGEXP_MARK: &str = "[[IsRegExp]]";

impl Vm {
    pub fn make_regexp(&mut self, pattern: &str, flags: &str) -> Result<Value, Value> {
        // Validate flags and pattern; report unsupported constructs as SyntaxError.
        if let Err(msg) = regex_is_valid(pattern, flags) {
            return Err(self.throw_syntax(&msg));
        }
        let source = if pattern.is_empty() { "(?:)" } else { pattern };
        // Every RegExp has the same four own slots in the same order, so the
        // shape is resolved once per realm and each object is one slot-vec
        // allocation — no per-key transition lookups.
        let shape = match &self.realm.regexp_shape {
            Some(s) => s.clone(),
            None => {
                let mut leaf = self.realm.shape_root.clone();
                // Hidden, fixed slots; only `lastIndex` is writable.
                for (k, flags) in [
                    (REGEXP_MARK, 0),
                    ("[[Source]]", 0),
                    ("[[Flags]]", 0),
                    ("lastIndex", crate::shape::ATTR_WRITABLE),
                ] {
                    leaf = leaf.transition_with(PropertyKey::str(k), flags);
                }
                self.realm.regexp_shape = Some(leaf.clone());
                leaf
            }
        };
        let hidden = |value: Value| PropertyKind::Data { value };
        // A dead RegExp's buffer when one is at hand.
        let mut slots = crate::value::spare_slots(4);
        slots.extend([
            // Hidden brand marker.
            hidden(Value::Bool(true)),
            // Internal source/flags strings used by exec to re-parse per call.
            hidden(Value::str(source)),
            hidden(Value::str(flags)),
            // The writable lastIndex data property.
            hidden(Value::Number(0.0)),
        ]);
        let o = self.alloc(ObjectData::new_shaped_with(
            Some(self.realm.regexp_proto),
            shape,
            slots,
            false,
        ));
        Ok(Value::Object(o))
    }
}

/// True if `v` is a RegExp object built by `make_regexp`.
pub fn is_regexp(v: &Value) -> bool {
    if let Value::Object(o) = v {
        return o.borrow().own_contains_key(&PropertyKey::str(REGEXP_MARK));
    }
    false
}

/// Read the stored source/flags strings off a RegExp object.
pub fn regexp_source_flags(o: &JsObject) -> (JsString, JsString) {
    // The stored strings themselves (a reference count each, or an inline
    // copy), not new `String`s: every exec and replace reads both.
    let b = o.borrow();
    let slot = |name: &str| match b.own_get(&PropertyKey::str(name)).and_then(|p| p.value()) {
        Some(Value::String(s)) => s.clone(),
        _ => JsString::new(""),
    };
    (slot("[[Source]]"), slot("[[Flags]]"))
}
