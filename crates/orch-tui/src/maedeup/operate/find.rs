//! `/` on the pages that are read: the log of events, Live Peek and the raw log (DESIGN.md §26.3).
//! It looks through what the page has read already. The text that is looked for stays on this
//! screen: no lookup, request or action ever takes it.
use super::{
    Operate, T,
    draw::{Sheet, count},
    over::Side,
};
use crate::{
    i18n::source_label,
    interaction::{editor::Editor, paste},
    maedeup::{mapping::plain, theme::*},
};
use orch_contract::{Locale, TextOrigin};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};
use std::{
    cell::{Cell, RefCell},
    ops::Range,
};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A recorded line on the sheet. What the screen adds to it (the age, the source, the key of the
/// selected row) is not searched.
pub(super) struct Entry {
    /// Names the line whatever comes in around it, and rises down the page.
    pub id: i64,
    /// Where it starts on the sheet.
    pub line: usize,
    /// Its spans, each with the byte its recorded text starts at.
    pub parts: Vec<(usize, usize)>,
}

/// The bytes that `labelled` puts before a text.
pub(super) fn label_len(l: Locale, origin: TextOrigin) -> usize {
    source_label(l, origin).len() + "[] ".len()
}

/// A place that was found. Its line has to read the same for it to be the same place.
#[derive(Clone)]
struct Spot {
    id: i64,
    start: usize,
    text: String,
}

/// What the page was searched for, and how far the person has come.
pub(super) struct Finder {
    word: RefCell<Editor>,
    typing: bool,
    at: RefCell<Option<Spot>>,
    /// The line that the person was at when the search began. Each letter looks from there.
    from: i64,
    /// How far the page was scrolled then, and whether it followed its newest line.
    view: Option<(u16, bool)>,
    /// The next drawing brings the place into view.
    aim: Cell<bool>,
    /// The width of the page when the place was last in view.
    shown: Cell<Option<u16>>,
    /// Which place the last drawing marked and how many there are. `None`: nothing was read yet.
    tally: Cell<Option<(Option<usize>, usize)>>,
    scope: Cell<T>,
}

impl Finder {
    fn new(from: i64, view: (u16, bool)) -> Self {
        Self {
            word: RefCell::default(),
            typing: true,
            at: RefCell::default(),
            from,
            view: Some(view),
            aim: Cell::new(false),
            shown: Cell::new(None),
            tally: Cell::new(None),
            scope: Cell::new(T::FindAll),
        }
    }

    /// Another page shows other lines. The text stays, the place does not.
    pub fn forget(&mut self) {
        self.release();
        self.from = i64::MAX;
        self.view = None;
    }

    /// The page goes away for a while. A place that was in view is brought there again.
    pub fn come_back(&self) {
        if self.shown.take().is_some() {
            self.aim.set(true);
        }
    }

    fn release(&self) {
        self.at.replace(None);
        self.aim.set(false);
        self.shown.set(None);
    }

    fn search(&self, lines: &[Line], entries: Vec<Entry>) -> Matches {
        let word = Folded::new(self.word.borrow().text()).text;
        let texts: Vec<String> = entries.iter().map(|e| recorded(e, lines)).collect();
        let found = texts.iter().enumerate().flat_map(|(n, text)| {
            let places = Folded::new(text).places(&word);
            places.into_iter().map(move |place| (n, place))
        });
        let found = found.collect();
        Matches {
            entries,
            texts,
            found,
        }
    }

    /// Mark the places on the sheet, and name the keys that lead from one to the next.
    pub fn mark(&self, sheet: &mut Sheet, entries: Option<Vec<Entry>>, scope: T) {
        sheet.keys = if self.typing {
            T::KeysFind
        } else {
            T::KeysFound
        };
        self.scope.set(scope);
        let Some(entries) = entries else {
            return self.tally.set(None);
        };
        let all = self.search(&sheet.lines, entries);
        let now = self.at.borrow().as_ref().and_then(|at| all.position(at));
        self.tally.set(Some((now, all.found.len())));
        for (n, entry) in all.entries.iter().enumerate() {
            let own = all.found.iter().enumerate().filter(|(_, (of, _))| *of == n);
            let own: Vec<_> = own
                .map(|(i, (_, place))| (place.clone(), now == Some(i)))
                .collect();
            if let Some(line) = sheet.lines.get_mut(entry.line).filter(|_| !own.is_empty()) {
                paint(line, entry, &own);
            }
        }
    }
}

/// Everything that was found on a page, from its top.
struct Matches {
    entries: Vec<Entry>,
    texts: Vec<String>,
    /// The entry and the bytes of its recorded text.
    found: Vec<(usize, Range<usize>)>,
}

impl Matches {
    fn position(&self, spot: &Spot) -> Option<usize> {
        self.found.iter().position(|(n, place)| {
            self.entries[*n].id == spot.id
                && place.start == spot.start
                && self.texts[*n] == spot.text
        })
    }

    fn order(&self, found: usize) -> (i64, usize) {
        let (n, place) = &self.found[found];
        (self.entries[*n].id, place.start)
    }

    /// The first place from here on, or the first of the page.
    fn after(&self, here: impl Fn((i64, usize)) -> bool) -> Option<usize> {
        let all = 0..self.found.len();
        let next = all.clone().find(|i| here(self.order(*i)));
        next.or_else(|| all.clone().next())
    }

    /// The last place up to here, or the last of the page.
    fn before(&self, here: impl Fn((i64, usize)) -> bool) -> Option<usize> {
        let all = 0..self.found.len();
        let last = all.clone().rev().find(|i| here(self.order(*i)));
        last.or_else(|| all.clone().next_back())
    }
}

fn recorded(entry: &Entry, lines: &[Line]) -> String {
    let Some(line) = lines.get(entry.line) else {
        return String::new();
    };
    let parts = entry.parts.iter();
    parts
        .filter_map(|(span, from)| line.spans.get(*span)?.content.get(*from..))
        .collect()
}

/// The style of the place that the person is at. Nothing else on these pages has it.
fn here() -> Style {
    Style::new().fg(BG).bg(GOLD)
}

fn paint(line: &mut Line<'static>, entry: &Entry, places: &[(Range<usize>, bool)]) {
    let mut passed = 0;
    let spans = std::mem::take(&mut line.spans);
    for (n, whole) in spans.into_iter().enumerate() {
        let Some((_, from)) = entry.parts.iter().find(|(span, _)| *span == n) else {
            line.spans.push(whole);
            continue;
        };
        let (label, text) = whole.content.split_at(*from);
        let mut push = |text: &str, style: Style| {
            if !text.is_empty() {
                line.spans.push(Span::styled(text.to_owned(), style));
            }
        };
        push(label, whole.style);
        let mut done = 0;
        for (place, current) in places {
            let clip = |at: usize| at.saturating_sub(passed).min(text.len());
            let (start, stop) = (clip(place.start).max(done), clip(place.end));
            if start < stop {
                push(&text[done..start], whole.style);
                let style = if *current {
                    here()
                } else {
                    whole.style.bg(EDGE).add_modifier(Modifier::UNDERLINED)
                };
                push(&text[start..stop], style);
                done = stop;
            }
        }
        push(&text[done..], whole.style);
        passed += text.len();
    }
}

/// A text in which letters compare equal whatever their case and however their parts were joined,
/// as in Korean from macOS. Whole letters only: "가" is not in "각".
struct Folded {
    text: String,
    /// Where each letter ends here, and where it ends in the source. The first is the start.
    ends: Vec<(usize, usize)>,
}

impl Folded {
    fn new(source: &str) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut ends = vec![(0, 0)];
        for (at, letter) in source.grapheme_indices(true) {
            let upper = letter.nfd().flat_map(char::to_uppercase);
            text.extend(upper.flat_map(char::to_lowercase));
            ends.push((text.len(), at + letter.len()));
        }
        Self { text, ends }
    }

    /// Where `word`, folded too, stands in the source. No two places share a letter.
    fn places(&self, word: &str) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        if word.trim().is_empty() {
            return out;
        }
        let letter = |at: usize| self.ends.binary_search_by_key(&at, |(end, _)| *end);
        let mut from = 0;
        while let Some(found) = self.text[from..].find(word) {
            let start = from + found;
            let stop = start + word.len();
            if let (Ok(first), Ok(last)) = (letter(start), letter(stop)) {
                out.push(self.ends[first].1..self.ends[last].1);
                from = stop;
            } else {
                from = self.text.ceil_char_boundary(start + 1);
            }
        }
        out
    }
}

/// The row of the window on which the place stands, counted from the top of the page.
fn row_of(lines: &[Line<'static>], width: u16) -> Option<usize> {
    let marked = |line: &Line| line.spans.iter().any(|span| span.style == here());
    let at = lines.iter().position(marked)?;
    let own = &lines[at..=at];
    // The window breaks a line between words, so only a drawing tells on which of its rows.
    let size = Rect::new(0, 0, width, u16::try_from(count(own, width)).ok()?);
    let mut drawn = Buffer::empty(size);
    Paragraph::new(own.to_vec())
        .wrap(Wrap { trim: false })
        .render(size, &mut drawn);
    let mut rows = 0..size.height;
    let row = rows.find(|y| (0..width).any(|x| drawn[(x, *y)].bg == GOLD))?;
    Some(count(&lines[..at], width) + usize::from(row))
}

impl Operate {
    fn finder(&self) -> Option<&Finder> {
        self.over.last()?.find.as_ref()
    }

    /// Whether the keys write the text to look for.
    pub(super) fn finding(&self) -> bool {
        self.finder().is_some_and(|f| f.typing)
    }

    pub(super) fn stop_typing(&mut self) {
        if let Some(finder) = self.over.last_mut().and_then(|over| over.find.as_mut()) {
            finder.typing = false;
        }
    }

    /// Whether the selected row is the place that was found, so that no new row takes over.
    pub(super) fn at_found_row(&self) -> bool {
        let Some(finder) = self.finder() else {
            return false;
        };
        let at = finder.at.borrow();
        at.as_ref()
            .is_some_and(|at| self.row_name() == Some(at.id.to_string()))
    }

    /// The end of the search. False if there was none.
    pub(super) fn end_find(&mut self) -> bool {
        let over = self.over.last_mut();
        over.is_some_and(|over| over.find.take().is_some())
    }

    /// The plain sheet of the open page, with its entries if it was read.
    fn entries_shown(&self) -> Option<(Sheet, Vec<Entry>)> {
        let page = &self.over.last()?.page;
        let side: Side = self.side(self.snapshot()?);
        Some((page.sheet(&side)?, page.entries(&side)?))
    }

    /// The first and the last line that the person has before them: the selected one, or all that
    /// the window shows.
    fn in_view(&self, lines: &[Line<'static>], entries: &[Entry]) -> Option<(i64, i64)> {
        if let Some(rows) = self.over_rows().filter(|rows| !rows.is_empty()) {
            let row = entries.get(self.row.min(rows.len() - 1))?;
            return Some((row.id, row.id));
        }
        let (top, width, height) = self.body.get();
        let bottom = top + usize::from(height);
        let (mut row, mut view) = (0, None);
        for (n, line) in lines.iter().enumerate() {
            let next = row + count(std::slice::from_ref(line), width);
            if let Some(entry) = entries.iter().find(|e| e.line == n)
                && next > top
                && row < bottom
            {
                let (first, _) = view.unwrap_or((entry.id, entry.id));
                view = Some((first, entry.id));
            }
            row = next;
        }
        view
    }

    /// `/`, and `n` and `N` while something is looked for. False if the page has another use for
    /// the key.
    pub(super) fn find_command(&mut self, code: KeyCode) -> bool {
        let Some(over) = self.over.last() else {
            return false;
        };
        let searched = over.find.is_some();
        match code {
            KeyCode::Char('/') if over.page.searchable() => {
                let view = self
                    .entries_shown()
                    .and_then(|(sheet, entries)| self.in_view(&sheet.lines, &entries));
                let from = view.map_or(i64::MAX, |(_, last)| last);
                let view = (self.scroll.get(), self.follow.get());
                if let Some(over) = self.over.last_mut() {
                    over.find = Some(Finder::new(from, view));
                }
            }
            KeyCode::Char('n') if searched => self.find_next(true),
            KeyCode::Char('N') if searched => self.find_next(false),
            _ => return false,
        }
        true
    }

    pub(super) fn find_key(&mut self, key: KeyEvent, _now: std::time::Instant) {
        let plain_key = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        let bang = key.code == KeyCode::Char('!') && key.modifiers == KeyModifiers::ALT;
        match key.code {
            KeyCode::Esc => {
                self.end_find();
            }
            KeyCode::Char(c) if bang || plain_key && paste::printable(c) => {
                self.write_to_find(c.encode_utf8(&mut [0; 4]));
            }
            _ if !plain_key => {}
            KeyCode::Down => self.find_next(true),
            KeyCode::Up => self.find_next(false),
            KeyCode::Enter => {
                let empty = self
                    .finder()
                    .is_none_or(|f| f.word.borrow().text().trim().is_empty());
                if empty {
                    self.end_find();
                } else {
                    self.stop_typing();
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {}
            code => {
                let Some(finder) = self.finder() else { return };
                let before = finder.word.borrow().text().to_owned();
                finder.word.borrow_mut().key(code, 1);
                if finder.word.borrow().text() != before {
                    self.find_again();
                }
            }
        }
    }

    /// A paste goes into the text to look for while that is being written.
    pub(super) fn paste_to_find(&mut self, text: &str) -> bool {
        let asks = self.asking() || self.dialog.is_some() || self.leaving.is_some();
        if asks || !self.finding() {
            return false;
        }
        // The pages show a tab as these spaces.
        let text = paste::plain(text).replace('\t', "    ");
        self.write_to_find(&text.trim_matches('\n').replace('\n', " "));
        true
    }

    fn write_to_find(&mut self, text: &str) {
        // No page shows a character that nobody can see, so none could ever be found.
        let text = plain(text);
        let written = self
            .finder()
            .is_some_and(|f| f.word.borrow_mut().insert(&text));
        if written {
            self.find_again();
        } else {
            self.tell(T::TooLong);
        }
    }

    /// The text changed: go to the place nearest to where the search began, upwards first, since
    /// the newest lines are at the bottom.
    fn find_again(&mut self) {
        let (Some(finder), Some((sheet, entries))) = (self.finder(), self.entries_shown()) else {
            return;
        };
        let all = finder.search(&sheet.lines, entries);
        let near = all.before(|(id, _)| id <= finder.from);
        let first = near.filter(|i| all.order(*i).0 <= finder.from);
        let to = first.or_else(|| all.after(|_| true));
        if to.is_none()
            && finder.at.borrow().is_some()
            && let Some((scroll, follow)) = finder.view
        {
            // Nothing has this text, so the page goes back to where the person was.
            let row = all.entries.iter().position(|e| e.id == finder.from);
            self.row = row.filter(|_| self.lists()).unwrap_or(self.row);
            self.scroll.set(scroll);
            self.follow.set(follow);
        }
        self.go_to_found(&all, to);
    }

    fn find_next(&mut self, down: bool) {
        let (Some(finder), Some((sheet, entries))) = (self.finder(), self.entries_shown()) else {
            return;
        };
        let view = self.in_view(&sheet.lines, &entries);
        let all = finder.search(&sheet.lines, entries);
        // In a list the arrows can have left the place since.
        let rows = self.lists();
        let at = finder.at.borrow().clone();
        let at = at.filter(|_| !rows || self.at_found_row());
        let to = match (at, view) {
            (Some(at), _) if down => all.after(|place| place > (at.id, at.start)),
            (Some(at), _) => all.before(|place| place < (at.id, at.start)),
            (None, Some((first, _))) if down => all.after(|(id, _)| id >= first),
            (None, Some((_, last))) => all.before(|(id, _)| id <= last),
            (None, None) => all.after(|_| true),
        };
        self.go_to_found(&all, to);
    }

    /// Whether the arrows select a row of this page.
    fn lists(&self) -> bool {
        self.over_rows().is_some_and(|rows| !rows.is_empty())
    }

    fn go_to_found(&mut self, all: &Matches, to: Option<usize>) {
        let Some(finder) = self.finder() else { return };
        let Some((n, place)) = to.and_then(|to| all.found.get(to)) else {
            return finder.release();
        };
        finder.at.replace(Some(Spot {
            id: all.entries[*n].id,
            start: place.start,
            text: all.texts[*n].clone(),
        }));
        finder.aim.set(true);
        self.follow.set(false);
        if self.lists() {
            self.row = *n;
            self.picked = None;
            self.scroll.set(0);
        }
    }

    /// Bring the place into view after a key led there, or when the window got another width.
    /// Returns whether it is in view: the page does not follow its newest line then.
    pub(super) fn find_view(
        &self,
        lines: &[Line<'static>],
        body: Rect,
        end: usize,
        offset: &mut usize,
    ) -> bool {
        let Some(finder) = self.finder() else {
            return false;
        };
        if self.follows() && self.follow.get() {
            // The person went to the bottom.
            finder.release();
            return false;
        }
        let Some(row) = row_of(lines, body.width) else {
            // The page is being read again, as after a lost connection. It comes back to the
            // place, unless another line stands there then.
            let waits = finder.tally.get().is_none() && finder.at.borrow().is_some();
            if waits {
                finder.come_back();
            }
            return waits;
        };
        let height = usize::from(body.height);
        let seen = |offset: usize| (offset..offset + height).contains(&row);
        let resized = finder.shown.get().is_some_and(|width| width != body.width);
        if (finder.aim.take() || resized) && !seen(*offset) {
            *offset = row.saturating_sub(height / 3).min(end);
        }
        let seen = seen(*offset);
        finder.shown.set(seen.then_some(body.width));
        seen
    }

    /// The rows that the search takes below the page.
    pub(super) fn find_height(&self) -> u16 {
        if self.finder().is_some() { 2 } else { 0 }
    }

    pub(super) fn draw_find(&self, l: Locale, r: Rect, b: &mut Buffer) {
        let Some(finder) = self.finder() else { return };
        let mut word = finder.word.borrow_mut();
        let blank = word.text().trim().is_empty();
        let (count, color) = match finder.tally.get() {
            None => (T::FindUnread.text(l).into(), MUTED),
            Some(_) if blank => (String::new(), MUTED),
            Some((_, 0)) => (T::FindNone.text(l).into(), RED),
            Some((None, all)) => (T::FindCount.fill(l, &[("all", &all.to_string())]), GOLD),
            Some((Some(at), all)) => (format!("{}/{all}", at + 1), GOLD),
        };
        let used = (count.width() as u16).min(r.width / 2);
        clipped(b, area(r, r.width - used, 0, used, 1), 0, &count, color);
        let label = format!("{}: ", T::FindWord.text(l));
        let start = (label.width() as u16).min(r.width);
        line(b, area(r, 0, 0, r.width - used, 1), 0, label, GOLD);
        let room = r.width.saturating_sub(start + used + 1);
        let field = area(r, start, 0, room, 1);
        if finder.typing {
            let view = word.viewport(room.into(), 1);
            let (mut column, mut shown) = (0, String::new());
            for letter in word.text().graphemes(true) {
                if column >= view.left {
                    shown.push_str(letter);
                }
                column += letter.width();
            }
            line(b, field, 0, shown, WHITE);
            let x = field.x + view.column.saturating_sub(view.left) as u16;
            let at = Position::new(x, field.y);
            let covered = self.asking()
                || self.dialog.is_some()
                || self.leaving.is_some()
                || self.palette.is_some();
            if field.contains(at) && !covered {
                self.cursor.set(Some(at));
            }
        } else {
            clipped(b, field, 0, word.text(), WHITE);
        }
        clipped(b, r, 1, finder.scope.get().text(l), MUTED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, word: &str) -> Vec<String> {
        let places = Folded::new(text).places(&Folded::new(word).text);
        places.into_iter().map(|at| text[at].to_owned()).collect()
    }

    #[test]
    fn a_word_is_found_whatever_its_case_and_however_its_letters_were_joined() {
        let apart: String = "저장소 가각".nfd().collect();
        let joined = "저장소";
        assert_eq!(found(&apart, joined), [joined.nfd().collect::<String>()]);
        let word: String = joined.nfd().collect();
        assert_eq!(found("새 저장소", &word), [joined]);
        assert_eq!(found("Error ERROR error", "eRRor").len(), 3);
        assert_eq!(found("ΟΔΟΣ οδος", "οδοσ").len(), 2);
        // Half of a letter is not that letter.
        assert_eq!(found("각", "가"), [""; 0]);
        assert_eq!(found("cafe\u{301}", "cafe"), [""; 0]);
        assert_eq!(found("aaaa", "aa").len(), 2);
        for (text, word) in [("abc", ""), ("a b", " "), ("", "a"), ("abc", "abcd")] {
            assert!(found(text, word).is_empty(), "{text:?} {word:?}");
        }
    }
}
