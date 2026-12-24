//! `session.clean_text` without a wrapper marker (§16.7): the one cleaner for text the
//! engine stores or shows to a model (worker reports, handoffs, diffs, event payloads, the
//! card title in a commit subject).
//!
//! It drops ANSI sequences and control, format, private-use and unassigned characters,
//! normalizes NFKC, masks secrets (`redact`) and turns `<` and `>` into `‹` and `›`, for
//! any script: Korean text is kept, not refused.

use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::redact::redact;

/// Of an OSC sequence that does not end on its line only the introducer goes, as in
/// `orch_contract::text`: the reference drops all that follows, up to the next ESC, which hid
/// the rest of a changed file from the judge.
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b\n]*(?:\x07|\x1b\\)|\x1b[@-_]")
        .expect("ANSI sequences")
});
static CONTROLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{C}&&[^\n\t]]").expect("control characters"));

/// `session._strip_controls`: ANSI sequences out, tab to space, line and paragraph
/// separators to newlines, other `\p{C}` characters out.
pub(crate) fn strip_controls(text: &str) -> String {
    let stripped = ANSI.replace_all(text, "");
    CONTROLS
        .replace_all(&stripped, "")
        .replace('\t', " ")
        .replace(['\u{2028}', '\u{2029}'], "\n")
}

/// Strip controls both before and after normalization, then mask sensitive spans and
/// neutralize tags.
pub(crate) fn clean_text(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let stripped = strip_controls(&text);
    // NFKC leaves ASCII as it is.
    let normalized = if stripped.is_ascii() {
        stripped
    } else {
        stripped.nfkc().collect()
    };
    redact(&strip_controls(&normalized))
        .replace('<', "\u{2039}")
        .replace('>', "\u{203a}")
}

#[cfg(test)]
mod tests {
    use super::clean_text;

    #[test]
    fn text_is_cleaned_as_the_reference_cleans_it() {
        assert_eq!(
            clean_text("a\x1b[31mred\x1b[0m\tb\r\nc<d>\x07"),
            "ared b\nc\u{2039}d\u{203a}"
        );
        assert_eq!(
            clean_text("제목\u{200b} <초안>\u{2028}\u{ff21}"),
            "제목 \u{2039}초안\u{203a}\nA"
        );
    }

    #[test]
    fn an_unfinished_sequence_hides_nothing_after_it() {
        assert_eq!(clean_text("a\x1b]0;title\x07b\x1b]8;;x\x1b\\c"), "abc");
        assert_eq!(clean_text("a\x1b]0;title\nb\x07c"), "a0;title\nbc");
        assert_eq!(clean_text("a\x1b]0;b\x1b[31mc"), "a0;bc");
        assert_eq!(clean_text("a\x1b]"), "a");
    }
}
