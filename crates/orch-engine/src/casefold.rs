//! Python's `str.casefold` (Unicode full case folding).
//!
//! Rust's `to_lowercase` is not the same: it keeps `ß` and the final sigma, and lowers
//! some letters that case folding leaves alone. Protection matching (`crate::protected`)
//! must fold exactly as the reference does, so the folding comes from a table generated
//! from Python's own `str.casefold` ([`UNICODE_VERSION`]).

#[path = "casefold_table.rs"]
mod table;

pub use table::{UNASSIGNED, UNICODE_VERSION};

/// The folding of one character: itself, or the table's text.
#[must_use]
pub fn fold_char(c: char) -> Option<&'static str> {
    let cp = u32::from(c);
    table::TABLE
        .binary_search_by_key(&cp, |(k, _)| *k)
        .ok()
        .map(|i| table::TABLE[i].1)
}

/// `text.casefold()`.
#[must_use]
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match fold_char(c) {
            Some(f) => out.push_str(f),
            None => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_folds_known_letters() {
        assert!(table::TABLE.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(casefold("Stra\u{df}e"), "strasse");
        assert_eq!(casefold("\u{3a3}\u{3c2}"), "\u{3c3}\u{3c3}");
        assert_eq!(casefold("\u{130}"), "i\u{307}");
        assert_eq!(casefold("\u{212a}"), "k");
        assert_eq!(casefold("CLAUDE.md"), "claude.md");
    }
}
