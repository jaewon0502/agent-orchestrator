//! Parse a Python file as `ast.parse` would accept it. Ruff's parser accepts the newest
//! grammar and has no nesting limit of its own, so before it runs the source is checked
//! against the limits of CPython 3.13's tokenizer (bracket depth, f-string depth,
//! indentation depth, tabs mixed with spaces) and against a bound on how deep the tree
//! can be, so that deep source is refused as Python refuses it rather than exhausting
//! the stack.

use ruff_python_ast::ModModule;
use ruff_python_ast::token::TokenKind;
use ruff_python_parser::{Mode, lexer};

/// CPython's `MAXLEVEL`: brackets open at once, an f-string's `{` included.
const MAX_BRACKETS: usize = 200;
/// CPython's `MAX_EXPR_NESTING` for f-strings: this many nested f-strings is refused.
const MAX_FSTRINGS: usize = 150;
/// CPython's `MAXINDENT`.
const MAX_INDENT: usize = 100;
/// The most nesting the tree may reach, counted as in `nesting_ok`. CPython refuses
/// most deep expressions well before it (5,968 unary operators, 9,994 `+` in a chain).
const MAX_DEPTH: usize = 10_000;
/// CPython's default `sys.get_int_max_str_digits()` for decimal integer literals.
const MAX_INT_DIGITS: usize = 4_300;

/// The module, or None where Python would raise (SyntaxError, a null byte, a limit).
pub(super) fn parse(text: &str) -> Option<ModModule> {
    if text.contains('\0') || text.starts_with('\u{feff}') || !limits_ok(text) {
        return None;
    }
    ruff_python_parser::parse_module(text)
        .ok()
        .map(ruff_python_parser::Parsed::into_syntax)
}

fn limits_ok(text: &str) -> bool {
    let mut lexer = lexer::lex(text, Mode::Module);
    let mut brackets = 0usize;
    let mut fstrings = 0usize;
    // Operators counted on each open bracket or f-string level, outermost first.
    let mut levels: Vec<usize> = vec![0];
    let mut depth = 0usize;
    let mut starts = Vec::new();
    let mut at_start = true;
    let mut previous = TokenKind::Newline;
    loop {
        let kind = lexer.next_token();
        match kind {
            TokenKind::EndOfFile => break,
            TokenKind::Unknown => return false,
            TokenKind::Comment
            | TokenKind::NonLogicalNewline
            | TokenKind::Indent
            | TokenKind::Dedent => continue,
            TokenKind::Newline => {
                at_start = true;
                levels = vec![0];
                depth = 0;
                previous = kind;
                continue;
            }
            _ => {}
        }
        if at_start {
            starts.push(lexer.current_range().start().to_usize());
            at_start = false;
        }
        // CPython 3.13 knows identifiers from Unicode 15.1 only.
        if kind == TokenKind::Identifier
            && !text[lexer.current_range()]
                .chars()
                .all(super::known_to_python)
        {
            return false;
        }
        // CPython's default 4,300-digit limit applies to non-zero decimal integer literals
        // (underscores excluded); hex/oct/bin and all-zero literals bypass it.
        if kind == TokenKind::Int {
            let raw = &text[lexer.current_range()];
            if !raw.starts_with('0')
                && raw.bytes().filter(u8::is_ascii_digit).count() > MAX_INT_DIGITS
            {
                return false;
            }
        }
        let top = levels.len() - 1;
        match kind {
            TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => {
                levels[top] += 1;
                depth += 1;
                brackets += 1;
                if brackets > MAX_BRACKETS {
                    return false;
                }
                levels.push(0);
            }
            TokenKind::FStringStart | TokenKind::TStringStart => {
                fstrings += 1;
                if fstrings >= MAX_FSTRINGS {
                    return false;
                }
                levels.push(0);
            }
            TokenKind::Rpar
            | TokenKind::Rsqb
            | TokenKind::Rbrace
            | TokenKind::FStringEnd
            | TokenKind::TStringEnd => {
                if matches!(kind, TokenKind::FStringEnd | TokenKind::TStringEnd) {
                    fstrings = fstrings.saturating_sub(1);
                } else {
                    brackets = brackets.saturating_sub(1);
                }
                if levels.len() > 1 {
                    depth -= levels.pop().unwrap_or(0);
                }
            }
            TokenKind::Comma => {
                depth -= levels[top];
                levels[top] = 0;
            }
            TokenKind::Semi if levels.len() == 1 => {
                depth = 0;
                levels[0] = 0;
            }
            // `not in` and `is not` are one comparison, which Ruff keeps flat.
            TokenKind::In if previous == TokenKind::Not => {}
            TokenKind::Not if previous == TokenKind::Is => {}
            _ if nests(kind) => {
                levels[top] += 1;
                depth += 1;
            }
            _ => {}
        }
        if depth + brackets + fstrings > MAX_DEPTH {
            return false;
        }
        previous = kind;
    }
    indentation_ok(text, &starts)
}

/// Tokens that can put the next part of an expression one level deeper in the tree:
/// operators that chain into nested nodes, attribute access, and the keywords that
/// start a nested expression. Comparisons and `and`/`or` stay flat in the tree.
fn nests(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::DoubleSlash
            | TokenKind::Percent
            | TokenKind::At
            | TokenKind::DoubleStar
            | TokenKind::Vbar
            | TokenKind::Amper
            | TokenKind::CircumFlex
            | TokenKind::LeftShift
            | TokenKind::RightShift
            | TokenKind::Tilde
            | TokenKind::Dot
            | TokenKind::Exclamation
            | TokenKind::Lambda
            | TokenKind::Await
            | TokenKind::Not
            | TokenKind::Else
            | TokenKind::Yield
            | TokenKind::For
            | TokenKind::Async
            | TokenKind::From
    )
}

/// CPython's tokenizer on the indentation of each logical line: too many levels, a
/// dedent to no open level, or tabs and spaces that do not order the same way at tab
/// size 8 and 1 (TabError).
fn indentation_ok(text: &str, starts: &[usize]) -> bool {
    let bytes = text.as_bytes();
    let mut stack = vec![(0usize, 0usize)];
    for &start in starts {
        let line = bytes[..start]
            .iter()
            .rposition(|&b| b == b'\n' || b == b'\r')
            .map_or(0, |i| i + 1);
        let (mut col, mut alt) = (0usize, 0usize);
        let mut plain = true;
        for &b in &bytes[line..start] {
            match b {
                b' ' => {
                    col += 1;
                    alt += 1;
                }
                b'\t' => {
                    col = (col / 8 + 1) * 8;
                    alt += 1;
                }
                b'\x0c' => {
                    col = 0;
                    alt = 0;
                }
                _ => {
                    plain = false;
                    break;
                }
            }
        }
        if !plain {
            continue;
        }
        let &(top, alt_top) = stack.last().unwrap_or(&(0, 0));
        if col == top {
            if alt != alt_top {
                return false;
            }
        } else if col > top {
            if stack.len() >= MAX_INDENT || alt <= alt_top {
                return false;
            }
            stack.push((col, alt));
        } else {
            while stack.len() > 1 && stack.last().is_some_and(|&(c, _)| col < c) {
                stack.pop();
            }
            let &(top, alt_top) = stack.last().unwrap_or(&(0, 0));
            if col != top || alt != alt_top {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested(open: &str, close: &str, n: usize) -> String {
        format!("x = {}y{}\n", open.repeat(n), close.repeat(n))
    }

    #[test]
    fn refuses_what_cpython_refuses() {
        super::super::on_big_stack(refuses_what_cpython_refuses_here);
    }

    fn refuses_what_cpython_refuses_here() {
        assert!(parse("caf\u{e9} = 1\n").is_some());
        assert!(parse("x\u{558} = 1\n").is_none());
        assert!(parse("f'{x\u{558}}'\n").is_none());
        assert!(parse(&nested("(", ")", 200)).is_some());
        assert!(parse(&nested("(", ")", 201)).is_none());
        let parens = |n: usize| format!("f'{{{}y{}}}'\n", "(".repeat(n), ")".repeat(n));
        assert!(parse(&parens(199)).is_some());
        assert!(parse(&parens(200)).is_none());
        assert!(parse("if x:\n  a\n \tb\n").is_none());
        assert!(parse("if x:\n\ta\n\tb\n").is_some());
        assert!(parse("x = 1\0\n").is_none());
        assert!(parse("\u{feff}x = 1\n").is_none());
        assert!(parse("x = \"\u{feff}\"\n").is_some());
        assert!(parse(&format!("x = {}\n", "9".repeat(4_300))).is_some());
        assert!(parse(&format!("x = {}\n", "9".repeat(4_301))).is_none());
        assert!(
            parse(&format!(
                "x = {}_{}\n",
                "9".repeat(2_000),
                "9".repeat(2_300)
            ))
            .is_some()
        );
        assert!(
            parse(&format!(
                "x = {}_{}\n",
                "9".repeat(2_000),
                "9".repeat(2_301)
            ))
            .is_none()
        );
        assert!(parse(&format!("x = 0x{}\n", "f".repeat(5_000))).is_some());
        assert!(parse(&format!("x = {}.0\n", "9".repeat(4_301))).is_some());
        assert!(parse(&format!("x = '{}'\n", "9".repeat(4_301))).is_some());
        assert!(parse(&format!("x = {}\n", "0".repeat(4_301))).is_some());
        assert!(parse("f'{x:{y:{z}}}'\n").is_some());
        let mut deep = String::new();
        for i in 0..100 {
            deep.push_str(&format!("{}if x:\n", " ".repeat(i)));
        }
        assert!(parse(&format!("{deep}{}pass\n", " ".repeat(100))).is_none());
        let mut fine = String::new();
        for i in 0..99 {
            fine.push_str(&format!("{}if x:\n", " ".repeat(i)));
        }
        assert!(parse(&format!("{fine}{}pass\n", " ".repeat(99))).is_some());
    }

    #[test]
    fn refuses_trees_deeper_than_the_bound() {
        super::super::on_big_stack(refuses_trees_deeper_than_the_bound_here);
    }

    fn refuses_trees_deeper_than_the_bound_here() {
        assert!(parse(&format!("x = {}1\n", "-".repeat(9_000))).is_some());
        assert!(parse(&format!("x = {}1\n", "-".repeat(10_001))).is_none());
        let chain = vec!["a"; 20_000].join(" < ");
        assert!(parse(&format!("x = {chain}\n")).is_some());
        let items = vec!["-a"; 20_000].join(", ");
        assert!(parse(&format!("x = [{items}]\n")).is_some());
    }
}
