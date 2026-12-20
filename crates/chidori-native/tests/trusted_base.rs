//! The trusted base, listed and pinned.
//!
//! Every place where the workspace's safety rests on code the Rust compiler
//! does not check — `unsafe` blocks, functions, impls and traits, foreign
//! (`extern`) blocks, `#[global_allocator]`, `#[no_mangle]`, `#[link]`,
//! `#[export_name]`, build scripts — and every crate's `unsafe_code` lint
//! setting, is listed in the generated part of `TRUSTED_BASE.md` at the
//! repository root, each with a hash of its text.
//!
//! This test regenerates that list and fails if it differs from the checked-in
//! one, so adding, removing or editing any trusted code cannot pass CI without
//! a visible change to `TRUSTED_BASE.md` for a reviewer to read. After
//! reviewing a change, re-bless with
//!
//! ```sh
//! CHIDORI_BLESS_TRUSTED_BASE=1 cargo test -p chidori-native --test trusted_base
//! ```
//!
//! Entries carry no line numbers (edits elsewhere in a file must not force a
//! re-bless); each is keyed by file, kind, the first line of its text and a
//! hash of its whitespace-normalised text, numbered when one file holds
//! identical entries. The scanner skips comments, strings, raw strings and
//! character literals, so `unsafe` in prose is not listed.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const BEGIN: &str = "<!-- BEGIN GENERATED: trusted-base -->";
const END: &str = "<!-- END GENERATED: trusted-base -->";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// FNV-1a, 64-bit: stable across Rust versions and platforms.
fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn normalise(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The source with every comment, string and char literal replaced by spaces
/// (newlines kept), so tokens can be found with plain text search while byte
/// offsets still index the original.
fn code_only(src: &str) -> Vec<u8> {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for c in &mut out[from..to.min(b.len())] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = src[i..].find('\n').map_or(b.len(), |n| i + n);
            blank(&mut out, i, end);
            i = end;
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let (mut depth, mut j) = (1, i + 2);
            while j < b.len() && depth > 0 {
                if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            blank(&mut out, i, j);
            i = j;
        } else if (c == b'r' || (c == b'b' && b.get(i + 1) == Some(&b'r')))
            && !prev_ident(b, i)
            && {
                let k = if c == b'b' { i + 2 } else { i + 1 };
                let mut h = k;
                while b.get(h) == Some(&b'#') {
                    h += 1;
                }
                b.get(h) == Some(&b'"')
            }
        {
            let k = if c == b'b' { i + 2 } else { i + 1 };
            let mut h = k;
            while b[h] == b'#' {
                h += 1;
            }
            let hashes = h - k;
            let close: String = std::iter::once('"')
                .chain(std::iter::repeat_n('#', hashes))
                .collect();
            let end = src[h + 1..]
                .find(&close)
                .map_or(b.len(), |n| h + 1 + n + close.len());
            blank(&mut out, i, end);
            i = end;
        } else if c == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            blank(&mut out, i, j + 1);
            i = j + 1;
        } else if c == b'\'' {
            // A char literal ('x', '\n', '\u{..}') or a lifetime ('a).
            let end = if b.get(i + 1) == Some(&b'\\') {
                src[i + 2..].find('\'').map(|n| i + 2 + n + 1)
            } else {
                let ch_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                (b.get(i + 1 + ch_len) == Some(&b'\'')).then_some(i + 2 + ch_len)
            };
            match end {
                Some(e) => {
                    blank(&mut out, i, e);
                    i = e;
                }
                None => i += 1,
            }
        } else {
            i += 1;
        }
    }
    out
}

fn prev_ident(b: &[u8], i: usize) -> bool {
    i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')
}

fn is_word_at(code: &[u8], i: usize, w: &str) -> bool {
    code[i..].starts_with(w.as_bytes())
        && !prev_ident(code, i)
        && code
            .get(i + w.len())
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
}

/// From `start`, the end of the item: through the matching `}` of the first
/// `{`, or through the first `;` if that comes first.
fn item_end(code: &[u8], start: usize) -> usize {
    let mut j = start;
    while j < code.len() && code[j] != b'{' && code[j] != b';' {
        j += 1;
    }
    if j >= code.len() || code[j] == b';' {
        return (j + 1).min(code.len());
    }
    let mut depth = 0;
    while j < code.len() {
        match code[j] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            _ => {}
        }
        j += 1;
    }
    code.len()
}

fn line_start(code: &[u8], i: usize) -> usize {
    code[..i]
        .iter()
        .rposition(|&c| c == b'\n')
        .map_or(0, |p| p + 1)
}

fn first_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or("").trim();
    let l = normalise(l);
    if l.chars().count() > 90 {
        format!("{}…", l.chars().take(90).collect::<String>())
    } else {
        l
    }
}

struct Entry {
    kind: &'static str,
    head: String,
    hash: u64,
}

fn scan_file(src: &str) -> Vec<Entry> {
    let code = code_only(src);
    let text = String::from_utf8_lossy(&code).into_owned();
    let mut out = Vec::new();
    let mut i = 0;
    // `unsafe` items nested in an already-listed item (an `unsafe fn` inside
    // an `unsafe impl`, a block inside a block) are covered by the outer hash.
    let mut covered_to = 0;
    while i < code.len() {
        if is_word_at(&code, i, "unsafe") && i >= covered_to {
            let after = text[i + 6..].trim_start();
            let kind = if after.starts_with('{') {
                "unsafe block"
            } else if after.starts_with("fn") {
                "unsafe fn"
            } else if after.starts_with("impl") {
                "unsafe impl"
            } else if after.starts_with("trait") {
                "unsafe trait"
            } else if after.starts_with("extern") {
                // `unsafe extern "C" fn(..)` type: part of a signature.
                "unsafe fn pointer type"
            } else {
                "unsafe (other)"
            };
            // Hash from the start of the line, so the binding or call around a
            // block is part of what is pinned.
            let from = line_start(&code, i);
            let end = if kind == "unsafe fn pointer type" {
                text[i..].find('\n').map_or(code.len(), |n| i + n)
            } else {
                item_end(&code, i)
            };
            let body = &src[from..end];
            out.push(Entry {
                kind,
                head: first_line(body),
                hash: fnv(&normalise(&String::from_utf8_lossy(&code[from..end]))),
            });
            if kind != "unsafe fn pointer type" {
                covered_to = end;
            }
            i += 6;
            continue;
        }
        if is_word_at(&code, i, "extern") && i >= covered_to {
            // A foreign block: `extern "C" {` (the ABI string is blanked).
            let after = text[i + 6..].trim_start();
            if after.starts_with('{') {
                let from = line_start(&code, i);
                let end = item_end(&code, i);
                out.push(Entry {
                    kind: "extern block",
                    head: first_line(&src[from..end]),
                    hash: fnv(&normalise(&src[from..end])),
                });
                covered_to = end;
            }
        }
        for (attr, kind) in [
            ("#[global_allocator]", "global allocator"),
            ("#[no_mangle]", "no_mangle"),
            ("#[unsafe(no_mangle)]", "no_mangle"),
            ("#[link(", "link attribute"),
            ("#[export_name", "export_name"),
        ] {
            if code[i..].starts_with(attr.as_bytes()) {
                let end = item_end(&code, i);
                out.push(Entry {
                    kind,
                    head: first_line(&src[i..end].replace('\n', " ")),
                    hash: fnv(&normalise(&src[i..end])),
                });
            }
        }
        i += 1;
    }
    // Crate-level lint attributes on `unsafe_code`.
    for l in src.lines() {
        let t = l.trim();
        if t.starts_with("#![") && t.contains("unsafe_code") {
            out.push(Entry {
                kind: "crate lint",
                head: normalise(t),
                hash: fnv(&normalise(t)),
            });
        }
    }
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut ents: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    ents.sort();
    for p in ents {
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if p.is_dir() {
            if name == "target" || name.starts_with('.') {
                continue;
            }
            rust_files(&p, out);
        } else if name.ends_with(".rs") {
            out.push(p);
        }
    }
}

fn generate() -> String {
    let root = repo_root();
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    let mut by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut totals: BTreeMap<&'static str, usize> = BTreeMap::new();
    for f in &files {
        let rel = f
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(f).unwrap();
        let mut rows = Vec::new();
        if f.file_name().is_some_and(|n| n == "build.rs") {
            rows.push(format!(
                "- build script (runs at build time) `{:016x}`",
                fnv(&normalise(&src))
            ));
            *totals.entry("build script").or_default() += 1;
        }
        let mut seen: BTreeMap<(String, String, u64), usize> = BTreeMap::new();
        for e in scan_file(&src) {
            *totals.entry(e.kind).or_default() += 1;
            let n = seen
                .entry((e.kind.to_string(), e.head.clone(), e.hash))
                .or_default();
            *n += 1;
            let suffix = if *n > 1 {
                format!(" (#{n})")
            } else {
                String::new()
            };
            rows.push(format!(
                "- {}: `{}` `{:016x}`{}",
                e.kind,
                e.head.replace('`', "'"),
                e.hash,
                suffix
            ));
        }
        if !rows.is_empty() {
            by_file.insert(rel, rows);
        }
    }
    let mut s = String::new();
    writeln!(s, "{BEGIN}").unwrap();
    writeln!(s).unwrap();
    writeln!(s, "Totals:").unwrap();
    writeln!(s).unwrap();
    for (k, v) in &totals {
        writeln!(s, "- {k}: {v}").unwrap();
    }
    for (f, rows) in by_file {
        writeln!(s).unwrap();
        writeln!(s, "### `{f}`").unwrap();
        writeln!(s).unwrap();
        for r in rows {
            writeln!(s, "{r}").unwrap();
        }
    }
    writeln!(s).unwrap();
    write!(s, "{END}").unwrap();
    s
}

#[test]
fn trusted_base_is_listed_and_unchanged() {
    let path = repo_root().join("TRUSTED_BASE.md");
    let doc = std::fs::read_to_string(&path).expect("TRUSTED_BASE.md at the repository root");
    let (b, e) = (
        doc.find(BEGIN).expect("begin marker"),
        doc.find(END).expect("end marker") + END.len(),
    );
    let want = generate();
    if doc[b..e] == want {
        return;
    }
    if std::env::var_os("CHIDORI_BLESS_TRUSTED_BASE").is_some() {
        let new = format!("{}{}{}", &doc[..b], want, &doc[e..]);
        std::fs::write(&path, new).unwrap();
        return;
    }
    let old: Vec<&str> = doc[b..e].lines().collect();
    let new: Vec<&str> = want.lines().collect();
    let mut diff = String::new();
    for l in &old {
        if !new.contains(l) {
            writeln!(diff, "- {l}").unwrap();
        }
    }
    for l in &new {
        if !old.contains(l) {
            writeln!(diff, "+ {l}").unwrap();
        }
    }
    panic!(
        "the trusted base changed (unsafe, foreign or allocator code, or a crate's \
         unsafe_code lint). Review the change, then re-bless TRUSTED_BASE.md with \
         CHIDORI_BLESS_TRUSTED_BASE=1 cargo test -p chidori-native --test trusted_base\n{diff}"
    );
}

#[test]
fn scanner_ignores_prose_and_literals() {
    let src = r##"
// unsafe in a comment
/* unsafe { nested /* unsafe */ } */
fn a() { let s = "unsafe { x }"; let r = r#"unsafe"#; let c = '{'; }
fn b<'a>(x: &'a u8) -> u8 { unsafe { core::ptr::read(x) } }
"##;
    let es = scan_file(src);
    assert_eq!(es.len(), 1, "only the real block is listed");
    assert_eq!(es[0].kind, "unsafe block");
    assert!(es[0].head.contains("unsafe { core::ptr::read(x) }"));
}

#[test]
fn engine_crate_forbids_unsafe_in_default_builds() {
    let lib = std::fs::read_to_string(repo_root().join("crates/chidori-js/src/lib.rs")).unwrap();
    assert!(
        lib.lines()
            .any(|l| l.trim() == "#![cfg_attr(not(feature = \"jit\"), forbid(unsafe_code))]"),
        "chidori-js must keep forbid(unsafe_code) outside the jit feature"
    );
}
