//! `/` in the pages that show a log (DESIGN.md §26.3). It looks through what is loaded, a line or
//! a row at a time, and moves only what is shown or selected.
use super::{
    Operate, Purpose, T,
    draw::{Sheet, count},
    page::Lines,
};
use crate::maedeup::{mapping::plain, theme::*};
use orch_contract::Locale;
use ratatui::{
    crossterm::event::KeyCode,
    style::{Color, Modifier, Style},
    text::Span,
};

const MATCH: Style = Style::new().fg(GOLD).add_modifier(Modifier::UNDERLINED);
/// The match that the person is at.
const HERE: Style = Style::new().fg(BG).bg(GOLD);

pub(super) struct Search {
    pub text: String,
    /// The line of the match that a key went to last.
    pub at: Option<usize>,
}

/// `text` in this color, with every place of what is looked for marked in it.
pub(super) fn mark(find: Option<&str>, text: String, color: Color) -> Vec<Span<'static>> {
    let (mut spans, mut end) = (Vec::new(), 0);
    if let Some(find) = find {
        // ASCII letters alone, so that every place in one text is the same place in the other.
        let find = find.to_ascii_lowercase();
        for (at, _) in text.to_ascii_lowercase().match_indices(&find) {
            spans.push(span(text[end..at].to_owned(), color));
            end = at + find.len();
            spans.push(Span::styled(text[at..end].to_owned(), MATCH));
        }
    }
    spans.push(span(text[end..].to_owned(), color));
    spans
}

fn hits(lines: &Lines) -> Vec<usize> {
    let marked = |s: &Span| s.style == MATCH || s.style == HERE;
    let hit = |n: &usize| lines[*n].spans.iter().any(marked);
    (0..lines.len()).filter(hit).collect()
}

impl Search {
    /// The selected row is where the person is, or the last match that a key went to.
    fn here(&self, sheet: &Sheet) -> Option<usize> {
        sheet.focus.map_or(self.at, |(first, _)| Some(first))
    }

    /// Say above the page what was found, and that `part` of the record was not looked through.
    pub fn show(&self, l: Locale, part: bool, sheet: &mut Sheet) {
        let hits = hits(&sheet.lines);
        let at = self
            .here(sheet)
            .and_then(|at| hits.iter().position(|n| *n == at));
        if let Some(n) = at {
            let spans = sheet.lines[hits[n]].spans.iter_mut();
            spans
                .filter(|s| s.style == MATCH)
                .for_each(|s| s.style = HERE);
        }
        let [at, all] = [at.map_or(0, |n| n + 1), hits.len()].map(|n| n.to_string());
        let mut found = T::FindAt.fill(l, &[("at", &at), ("all", &all)]);
        if part {
            found.push_str(&format!(" · {}", T::FindPart.text(l)));
        }
        sheet.about = format!("{found} · \"{}\" · {}", plain(&self.text), sheet.about);
        sheet.keys = T::KeysFound;
    }
}

impl Operate {
    pub(super) fn finding(&self) -> bool {
        let draft = self.draft.borrow();
        draft.as_ref().is_some_and(|d| d.purpose == Purpose::Search)
    }

    /// Whether the person looks at a match. New lines do not move it away then.
    pub(super) fn at_match(&self) -> bool {
        let search = self.over.last().and_then(|over| over.search.as_ref());
        search.is_some_and(|search| search.at.is_some())
    }

    /// Enter on the line of a search. An empty one ends the search.
    pub(super) fn start_search(&mut self) {
        let text = self.draft.take().map(|d| d.editor.text().trim().to_owned());
        if let Some(over) = self.over.last_mut() {
            let text = text.filter(|text| !text.is_empty());
            over.search = text.map(|text| Search { text, at: None });
        }
        self.go_to_match(KeyCode::Enter);
    }

    /// `n` and `N` go round the page, and Enter goes to its first match.
    pub(super) fn go_to_match(&mut self, code: KeyCode) {
        let Some(sheet) = self.over_sheet() else {
            return;
        };
        let Some(search) = self.over.last_mut().and_then(|o| o.search.as_mut()) else {
            return;
        };
        let (hits, here) = (hits(&sheet.lines), search.here(&sheet));
        let next = match code {
            KeyCode::Char('n') => hits.iter().find(|n| Some(**n) > here),
            KeyCode::Char('N') => hits.iter().rfind(|n| Some(**n) < here).or(hits.last()),
            _ => None,
        };
        let Some(&line) = next.or(hits.first()) else {
            return;
        };
        search.at = Some(line);
        if let Some((first, stop)) = sheet.focus {
            // Only the selected row has more lines than its own.
            self.row = if line > first {
                line + 1 + first - stop
            } else {
                line
            };
            self.picked = None;
            self.scroll.set(0);
        } else {
            let (_, width, height) = self.body.get();
            let above = count(&sheet.lines[..line], width);
            let top = above.saturating_sub(usize::from(height / 2));
            self.scroll.set(u16::try_from(top).unwrap_or(u16::MAX));
            self.follow.set(false);
        }
    }
}
