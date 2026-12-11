//! Refactor rule R5 (crates/orch-engine/PORTING.md): the engine sends message keys and
//! arguments, never Korean sentences. This test fails when a string or char literal in the
//! non-test `src/` code of an engine-side crate holds Hangul. Comments may; `#[cfg(test)]`
//! modules and `tests/` may (Hangul path fixtures live there).
//!
//! A small Rust lexer finds the literals: line and nested block comments, plain, byte and C
//! strings with their escapes (`\u{..}` included), raw strings, and chars told apart from
//! lifetimes.

use std::path::{Path, PathBuf};

const ENGINE_CRATES: [&str; 5] = [
    "orch-engine",
    "orch-store",
    "orch-adapter-claude",
    "orch-adapter-agy",
    "orch-client",
];

fn is_hangul(c: char) -> bool {
    matches!(
        u32::from(c),
        0xAC00..=0xD7A3 | 0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xD7B0..=0xD7FF
    )
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    /// A literal's value (escapes decoded) and its line.
    Lit(String, usize),
    Ident(String),
    Punct(char),
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Decodes one escape after a backslash at `chars[i]`; returns the text and the next index.
fn escape(chars: &[char], i: usize) -> (String, usize) {
    match chars.get(i + 1) {
        Some('u') if chars.get(i + 2) == Some(&'{') => {
            let end = (i + 3..chars.len())
                .find(|&j| chars[j] == '}')
                .unwrap_or(chars.len());
            let hex: String = chars[i + 3..end].iter().filter(|c| **c != '_').collect();
            let c = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32);
            (c.map(String::from).unwrap_or_default(), end + 1)
        }
        Some('x') => (String::new(), i + 4),
        // A line continuation skips the newline and the next line's leading whitespace.
        Some('\n') => {
            let mut j = i + 2;
            while chars.get(j).is_some_and(|c| c.is_whitespace()) {
                j += 1;
            }
            (String::new(), j)
        }
        Some(c) => (c.to_string(), i + 2),
        None => (String::new(), i + 1),
    }
}

fn lex(src: &str) -> Vec<Tok> {
    let chars: Vec<char> = src.chars().collect();
    let mut toks = Vec::new();
    let (mut i, mut line) = (0usize, 1usize);
    let count_lines = |s: &[char]| s.iter().filter(|c| **c == '\n').count();
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let (start, mut depth) = (i, 0usize);
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            line += count_lines(&chars[start..i.min(chars.len())]);
        } else if let Some((value, end)) = raw_string(&chars, i) {
            toks.push(Tok::Lit(value, line));
            line += count_lines(&chars[i..end]);
            i = end;
        } else if c == '"' || (matches!(c, 'b' | 'c') && next == Some('"')) {
            let start = i;
            let mut j = if c == '"' { i + 1 } else { i + 2 };
            let mut value = String::new();
            while j < chars.len() && chars[j] != '"' {
                if chars[j] == '\\' {
                    let (s, k) = escape(&chars, j);
                    value.push_str(&s);
                    j = k;
                } else {
                    value.push(chars[j]);
                    j += 1;
                }
            }
            toks.push(Tok::Lit(value, line));
            i = (j + 1).min(chars.len());
            line += count_lines(&chars[start..i]);
        } else if c == '\'' || (c == 'b' && next == Some('\'')) {
            let q = if c == '\'' { i } else { i + 1 };
            match (chars.get(q + 1), chars.get(q + 2)) {
                (Some('\\'), _) => {
                    let (s, k) = escape(&chars, q + 1);
                    toks.push(Tok::Lit(s, line));
                    i = (k + 1).min(chars.len()); // past the closing quote
                }
                (Some(ch), Some('\'')) => {
                    toks.push(Tok::Lit(ch.to_string(), line));
                    i = q + 3;
                }
                _ => {
                    // A lifetime or label: the quote, then an identifier.
                    toks.push(Tok::Punct('\''));
                    i = q + 1;
                }
            }
        } else if is_ident_start(c) {
            let start = i;
            while i < chars.len() && is_ident(chars[i]) {
                i += 1;
            }
            toks.push(Tok::Ident(chars[start..i].iter().collect()));
        } else {
            toks.push(Tok::Punct(c));
            i += 1;
        }
    }
    toks
}

/// A raw string (`r"…"`, `r#"…"#`, `br…`, `cr…`) starting at `i`: its value and end.
fn raw_string(chars: &[char], i: usize) -> Option<(String, usize)> {
    if i > 0 && is_ident(chars[i - 1]) {
        return None;
    }
    let mut j = i;
    if matches!(chars.get(j), Some('b' | 'c')) {
        j += 1;
    }
    if chars.get(j) != Some(&'r') {
        return None;
    }
    j += 1;
    let mut hashes = 0;
    while chars.get(j) == Some(&'#') {
        hashes += 1;
        j += 1;
    }
    if chars.get(j) != Some(&'"') {
        return None; // `r#ident` or an identifier starting with r
    }
    let body = j + 1;
    let mut k = body;
    while k < chars.len() {
        if chars[k] == '"' && (1..=hashes).all(|h| chars.get(k + h) == Some(&'#')) {
            return Some((chars[body..k].iter().collect(), k + 1 + hashes));
        }
        k += 1;
    }
    Some((chars[body..].iter().collect(), chars.len()))
}

/// The tokens outside `#[cfg(test)]` modules, and the names of out-of-line test modules.
fn non_test(toks: &[Tok]) -> (Vec<Tok>, Vec<String>) {
    let punct = |t: Option<&Tok>, c: char| t == Some(&Tok::Punct(c));
    let ident = |t: Option<&Tok>, s: &str| matches!(t, Some(Tok::Ident(x)) if x == s);
    let cfg_test = |i: usize| {
        punct(toks.get(i), '#')
            && punct(toks.get(i + 1), '[')
            && ident(toks.get(i + 2), "cfg")
            && punct(toks.get(i + 3), '(')
            && ident(toks.get(i + 4), "test")
            && punct(toks.get(i + 5), ')')
            && punct(toks.get(i + 6), ']')
    };
    let (mut out, mut files) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < toks.len() {
        if !cfg_test(i) {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        let mut j = i + 7;
        // Further attributes: `#[...]`.
        while punct(toks.get(j), '#') && punct(toks.get(j + 1), '[') {
            let mut depth = 0;
            while j < toks.len() {
                match &toks[j] {
                    Tok::Punct('[') => depth += 1,
                    Tok::Punct(']') => {
                        depth -= 1;
                        if depth == 0 {
                            j += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        if ident(toks.get(j), "pub") {
            j += 1;
            if punct(toks.get(j), '(') {
                while j < toks.len() && !punct(toks.get(j), ')') {
                    j += 1;
                }
                j += 1;
            }
        }
        let is_mod = ident(toks.get(j), "mod");
        let name = match toks.get(j + 1) {
            Some(Tok::Ident(n)) if is_mod => Some(n.clone()),
            _ => None,
        };
        match name {
            Some(n) if punct(toks.get(j + 2), ';') => {
                files.push(n);
                i = j + 3;
            }
            Some(_) if punct(toks.get(j + 2), '{') => {
                let mut depth = 0;
                let mut k = j + 2;
                while k < toks.len() {
                    match &toks[k] {
                        Tok::Punct('{') => depth += 1,
                        Tok::Punct('}') => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
                i = k + 1;
            }
            // `#[cfg(test)]` on something other than a module: only that attribute is test
            // code, so the item it marks is still checked.
            _ => i += 7,
        }
    }
    (out, files)
}

/// `(line, literal)` for each literal with Hangul, and the out-of-line test modules.
fn hangul_literals(src: &str) -> (Vec<(usize, String)>, Vec<String>) {
    let (toks, files) = non_test(&lex(src));
    let found = toks
        .into_iter()
        .filter_map(|t| match t {
            Tok::Lit(v, line) if v.chars().any(is_hangul) => Some((line, v)),
            _ => None,
        })
        .collect();
    (found, files)
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// The module files that `#[cfg(test)] mod name;` in `file` points to.
fn test_module_files(file: &Path, names: &[String]) -> Vec<PathBuf> {
    let dir = file.parent().unwrap_or(Path::new("."));
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let base = if matches!(stem, "mod" | "lib" | "main") {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    };
    names
        .iter()
        .flat_map(|n| [base.join(format!("{n}.rs")), base.join(n).join("mod.rs")])
        .collect()
}

#[test]
fn engine_sources_hold_no_hangul_literals() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut problems = Vec::new();
    let mut checked = 0;
    for name in ENGINE_CRATES {
        let src = crates.join(name).join("src");
        if !src.is_dir() {
            continue; // a crate this lane has not created yet
        }
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let mut skip: Vec<PathBuf> = Vec::new();
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap();
            let (_, names) = hangul_literals(&text);
            skip.extend(test_module_files(f, &names));
        }
        for f in files.iter().filter(|f| !skip.contains(f)) {
            let text = std::fs::read_to_string(f).unwrap();
            checked += 1;
            for (line, lit) in hangul_literals(&text).0 {
                let shown: String = lit.chars().take(40).collect();
                problems.push(format!("{}:{line}: {shown:?}", f.display()));
            }
        }
    }
    assert!(checked > 0, "no engine source found");
    assert!(
        problems.is_empty(),
        "Korean text belongs to the screens (R5): send a MessageKey instead\n{}",
        problems.join("\n")
    );
}

#[test]
fn lexer_finds_literals_not_comments() {
    let src = r####"
// 주석은 된다
/* 블록 /* 중첩 */ 주석 */
fn a() -> &'static str { "plain" }
fn b() -> char { '가' }
fn c() -> &'static [u8] { b"\xea" }
fn d() -> &'static str { "\u{AC00}" }
fn e() -> &'static str { r#"raw "quoted" 한글"# }
fn f<'a>(x: &'a str) -> &'a str { 'outer: loop { break 'outer x; } }
fn g() -> &'static str { "escaped \" 한" }
fn h() -> &'static str { "line\
    joined" }
fn r#match() -> char { '\'' }
"####;
    let (found, _) = hangul_literals(src);
    let lines: Vec<usize> = found.iter().map(|(l, _)| *l).collect();
    assert_eq!(lines, [5, 7, 8, 10], "{found:?}");
    assert_eq!(found[1].1, "\u{AC00}");
}

#[test]
fn test_modules_are_skipped() {
    let src = r#"
pub fn shown() -> &'static str { "ok" }
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod tests {
    fn fixture() -> &'static str { "한글 경로" }
    mod inner { fn f() -> char { '}' } fn g() -> &'static str { "}" } }
}
#[cfg(test)]
mod more;
#[cfg(test)]
fn not_a_module() -> &'static str { "여기는 검사" }
const AFTER: &str = "뒤";
"#;
    let (found, files) = hangul_literals(src);
    let lines: Vec<usize> = found.iter().map(|(l, _)| *l).collect();
    assert_eq!(lines, [12, 13], "{found:?}");
    assert_eq!(files, ["more"]);
    let paths = test_module_files(Path::new("/c/src/human/server.rs"), &files);
    assert_eq!(paths[0], Path::new("/c/src/human/server/more.rs"));
    let paths = test_module_files(Path::new("/c/src/lib.rs"), &files);
    assert_eq!(paths[1], Path::new("/c/src/more/mod.rs"));
}
