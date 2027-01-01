//! A draft contains committed text only. Offsets always address the original UTF-8
//! string; terminal columns are measured separately for vertical movement and scrolling.
use super::paste;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{borrow::Cow, collections::VecDeque, ops::Range};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

pub const MAX_BYTES: usize = 256 * 1024;

/// How many steps back the draft remembers.
const MAX_STEPS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteChip {
    pub bytes: Range<usize>,
    pub lines: usize,
    pub redacted: bool,
}

/// Absolute, zero-based logical lines and terminal columns (no soft wrapping).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Viewport {
    pub top: usize,
    pub left: usize,
    pub row: usize,
    pub column: usize,
}

/// How a step grows while the person goes on in the same way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Typed,
    Rubbed,
    Whole,
}

/// One change of the text, with what it takes to go back before it.
struct Change {
    step: Step,
    at: usize,
    removed: String,
    added: usize,
    cursor: usize,
    chips: Vec<PasteChip>,
}

/// What a word is made of. Blanks only part words.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Blank,
    Word,
    Mark,
}

fn class(grapheme: &str) -> Class {
    match grapheme.chars().next() {
        Some(c) if c.is_alphanumeric() || c == '_' => Class::Word,
        Some(c) if !c.is_whitespace() => Class::Mark,
        _ => Class::Blank,
    }
}

#[derive(Default)]
pub struct Editor {
    text: String,
    cursor: usize,
    preferred_column: Option<usize>,
    top: usize,
    left: usize,
    chips: Vec<PasteChip>,
    changes: VecDeque<Change>,
}

pub(super) fn cell_width(grapheme: &str, column: usize) -> usize {
    if grapheme == "\t" {
        4 - column % 4
    } else {
        grapheme.width()
    }
}

// The byte and column after each cluster. A tab is measured from the start of its line.
fn positions(line: &str) -> impl Iterator<Item = (usize, usize)> {
    let mut column = 0;
    line.grapheme_indices(true).map(move |(byte, g)| {
        column += cell_width(g, column);
        (byte + g.len(), column)
    })
}

fn width(line: &str) -> usize {
    positions(line).last().map_or(0, |(_, col)| col)
}

fn show_as_chip(text: &str, redacted: bool) -> bool {
    redacted || text.contains('\n') || text.chars().nth(300).is_some()
}

fn boundary(text: &str, offset: usize) -> bool {
    GraphemeCursor::new(offset, text.len(), true)
        .is_boundary(text, 0)
        .expect("complete UTF-8 buffer")
}

fn step(text: &str, offset: usize, forward: bool) -> usize {
    let mut cursor = GraphemeCursor::new(offset, text.len(), true);
    if forward {
        cursor.next_boundary(text, 0)
    } else {
        cursor.prev_boundary(text, 0)
    }
    .expect("complete UTF-8 buffer")
    .unwrap_or(offset)
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Snap a hit inside a multi-byte or multi-scalar glyph to its leading edge.
    pub fn set_cursor(&mut self, offset: usize) {
        let byte = self.text.floor_char_boundary(offset);
        self.cursor = if boundary(&self.text, byte) {
            byte
        } else {
            step(&self.text, byte, false)
        };
        self.preferred_column = None;
    }

    pub fn chips(&self) -> &[PasteChip] {
        &self.chips
    }

    /// Use grapheme distance in a gap. The left chip owns a shared boundary or tie.
    pub(crate) fn current_paste(&self) -> Option<Range<usize>> {
        let index = self
            .chips
            .partition_point(|chip| chip.bytes.end < self.cursor);
        let (left, right) = self.chips.split_at(index);
        let nearest = match (left.last(), right.first()) {
            (Some(left), Some(right)) if self.cursor < right.bytes.start => {
                let before = self.text[left.bytes.end..self.cursor]
                    .graphemes(true)
                    .count();
                let after = self.text[self.cursor..right.bytes.start]
                    .graphemes(true)
                    .count();
                if before <= after { left } else { right }
            }
            (_, Some(right)) => right,
            (left, None) => left?,
        };
        Some(nearest.bytes.clone())
    }

    /// Replace one chip after a successful external edit. Report both changes
    /// and masking so the caller can preserve its viewport after an unchanged save.
    pub(crate) fn edit_paste(
        &mut self,
        range: Range<usize>,
        saved: &str,
    ) -> Result<(bool, bool), ()> {
        if saved.len() > MAX_BYTES || !self.chips.iter().any(|chip| chip.bytes == range) {
            return Err(());
        }
        self.splice_paste(range, &paste::plain(saved), true)
    }

    /// Insert the cleaned terminal paste at the caret. A search box uses plain text.
    pub(crate) fn insert_paste(&mut self, clean: &str, chips: bool) -> Result<bool, ()> {
        self.splice_paste(self.cursor..self.cursor, clean, chips)
            .map(|(_, masked)| masked)
    }

    fn splice_paste(
        &mut self,
        range: Range<usize>,
        clean: &str,
        chips: bool,
    ) -> Result<(bool, bool), ()> {
        if clean.len() > MAX_BYTES {
            return Err(());
        }
        let mut joined = self.text.clone();
        joined.replace_range(range.clone(), clean);
        let (affected, replacement) =
            paste::redact_splice(&joined, range.start..range.start + clean.len());
        let masked = matches!(replacement, Cow::Owned(_));
        let start = affected.start;
        let end = self.text.len() - (joined.len() - affected.end);
        if self.text[start..end] == *replacement {
            return Ok((false, masked));
        }
        let editing = !range.is_empty();
        let redacted = masked
            || (editing
                && replacement.contains(paste::MASK)
                && self
                    .chips
                    .iter()
                    .any(|chip| chip.bytes == range && chip.redacted));
        // Retain the caret's position in the surrounding draft on an external edit.
        // A new terminal paste instead moves it to the end of the inserted text.
        let cursor = if self.cursor >= end {
            self.cursor - end + start + replacement.len()
        } else if masked && self.cursor > start {
            start + replacement.len()
        } else if self.cursor > start {
            start + (self.cursor - start).min(replacement.len())
        } else {
            self.cursor
        };
        if !self.replace(
            start..end,
            &replacement,
            chips && show_as_chip(&replacement, redacted),
            redacted,
        ) {
            return Err(());
        }
        if editing {
            self.set_cursor(cursor);
        }
        Ok((true, masked))
    }

    /// Rescan typed text on explicit submission. Move untouched chips with their
    /// text and keep each newly masked value independently removable.
    pub(crate) fn mask_before_submit(&mut self) -> Result<bool, ()> {
        let mut matches = paste::credential_ranges(&self.text)
            .map(|(_, value)| value)
            .peekable();
        if matches.peek().is_none() {
            return Ok(false);
        }
        let mut original = self.chips.iter().peekable();
        let mut safe = String::with_capacity(self.text.len());
        let mut chips = Vec::new();
        let (mut previous, mut cursor) = (0, self.cursor);
        for next in matches.map(Some).chain(std::iter::once(None)) {
            let until = next.as_ref().map_or(self.text.len(), |value| value.start);
            let base = safe.len();
            while let Some(chip) = original.next_if(|c| c.bytes.end <= until) {
                let start = base + (chip.bytes.start - previous);
                chips.push(PasteChip {
                    bytes: start..start + chip.bytes.len(),
                    lines: chip.lines,
                    redacted: chip.redacted,
                });
            }
            safe.push_str(&self.text[previous..until]);
            if (previous..=until).contains(&self.cursor) {
                cursor = base + (self.cursor - previous);
            }
            let Some(value) = next else {
                break;
            };
            // A chip overlapping a replaced value no longer has its original payload.
            while original.next_if(|c| c.bytes.start < value.end).is_some() {}
            let start = safe.len();
            safe.push_str(paste::MASK);
            chips.push(PasteChip {
                bytes: start..safe.len(),
                lines: 1,
                redacted: true,
            });
            if value.start < self.cursor && self.cursor < value.end {
                cursor = safe.len();
            }
            previous = value.end;
        }
        if safe.len() > MAX_BYTES {
            return Err(());
        }
        self.chips = chips;
        self.text = safe;
        // A step back would show the secret again.
        self.changes.clear();
        self.set_cursor(cursor);
        Ok(true)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Put this in the place of the whole text. Unlike [`Self::clear`], it can be undone.
    pub(crate) fn set(&mut self, text: &str) -> bool {
        self.replace(0..self.text.len(), text, false, false)
    }

    /// Insert already-cleaned text. An oversized edit leaves the draft intact.
    pub fn insert(&mut self, text: &str) -> bool {
        self.replace(self.cursor..self.cursor, text, false, false)
    }

    /// Keep the sanitized payload in the draft, never the localized chip label.
    pub fn paste(&mut self, text: &str, redacted: bool) -> bool {
        self.replace(
            self.cursor..self.cursor,
            text,
            show_as_chip(text, redacted),
            redacted,
        )
    }

    fn replace(&mut self, range: Range<usize>, text: &str, chip: bool, redacted: bool) -> bool {
        if text.len() > MAX_BYTES - (self.text.len() - range.len())
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            return false;
        }
        if text.is_empty() && range.is_empty() {
            return true;
        }
        self.remember(&range, text, chip);
        self.text.replace_range(range.clone(), text);
        let end = range.start + text.len();
        // A chip owns the exact UTF-8 bytes pasted, even when a combining mark
        // joins a neighboring glyph. Only an edit inside the chip expands it.
        self.chips.retain_mut(|old| {
            if old.bytes.start >= range.end {
                old.bytes.start = old.bytes.start - range.end + end;
                old.bytes.end = old.bytes.end - range.end + end;
            } else if old.bytes.end > range.start {
                return false;
            }
            true
        });
        let aligned = boundary(&self.text, end);
        if chip {
            let i = self.chips.partition_point(|c| c.bytes.end <= range.start);
            self.chips.insert(
                i,
                PasteChip {
                    bytes: range.start..end,
                    lines: 1 + text.matches('\n').count(),
                    redacted,
                },
            );
        }
        self.cursor = if aligned {
            end
        } else {
            step(&self.text, end, true)
        };
        self.preferred_column = None;
        true
    }

    /// Note how to go back before this change. Letters are undone by the word, and so are letters
    /// that were rubbed out one after the other.
    fn remember(&mut self, range: &Range<usize>, text: &str, chip: bool) {
        let removed = &self.text[range.clone()];
        let one = |text: &str| text.graphemes(true).count() == 1;
        let touched = |c: &PasteChip| c.bytes.start < range.end && range.start < c.bytes.end;
        let step = if chip || self.chips.iter().any(touched) {
            Step::Whole
        } else if range.is_empty() && one(text) && text != "\n" {
            Step::Typed
        } else if text.is_empty() && range.end == self.cursor && one(removed) {
            Step::Rubbed
        } else {
            Step::Whole
        };
        let before = self.text[..range.start].chars().next_back();
        let new_word = before.is_some_and(char::is_whitespace) && !text.trim().is_empty();
        if let Some(last) = self.changes.back_mut().filter(|last| last.step == step) {
            match step {
                Step::Typed if last.at + last.added == range.start && !new_word => {
                    last.added += text.len();
                    return;
                }
                Step::Rubbed if range.end == last.at => {
                    last.removed.insert_str(0, removed);
                    last.at = range.start;
                    return;
                }
                _ => {}
            }
        }
        if self.changes.len() == MAX_STEPS {
            self.changes.pop_front();
        }
        self.changes.push_back(Change {
            step,
            at: range.start,
            removed: removed.to_owned(),
            added: text.len(),
            cursor: self.cursor,
            chips: self.chips.clone(),
        });
    }

    fn undo(&mut self) {
        let Some(last) = self.changes.pop_back() else {
            return;
        };
        self.text
            .replace_range(last.at..last.at + last.added, &last.removed);
        self.chips = last.chips;
        self.cursor = last.cursor;
    }

    /// The end of the line that is drawn. A line break inside a paste is not drawn.
    fn edge(&self, forward: bool) -> usize {
        let mut at = self.cursor;
        loop {
            let end = if forward {
                self.line_end(at)
            } else {
                self.line_start(at)
            };
            let Some(line_break) = (if forward {
                Some(end)
            } else {
                end.checked_sub(1)
            }) else {
                return end;
            };
            let Some(chip) = self.chips.iter().find(|c| c.bytes.contains(&line_break)) else {
                return end;
            };
            at = if forward {
                chip.bytes.end
            } else {
                chip.bytes.start
            };
        }
    }

    /// Where the word next to the caret ends. A paste is one word. With `marks` a word goes on
    /// until the next blank.
    fn word(&self, forward: bool, marks: bool) -> usize {
        let (mut at, mut within) = (self.cursor, None);
        loop {
            let chip = self.chips.iter().find(|c| {
                if forward {
                    c.bytes.contains(&at)
                } else {
                    c.bytes.start < at && at <= c.bytes.end
                }
            });
            if let Some(chip) = chip {
                return match within {
                    Some(_) => at,
                    None if forward => chip.bytes.end,
                    None => chip.bytes.start,
                };
            }
            let next = step(&self.text, at, forward);
            if next == at {
                return at;
            }
            let class = match class(&self.text[at.min(next)..at.max(next)]) {
                Class::Mark if marks => Class::Word,
                class => class,
            };
            if within.is_some_and(|within| within != class) {
                return at;
            }
            within = within.or((class != Class::Blank).then_some(class));
            at = next;
        }
    }

    /// Delete from the caret to this place. A paste that is touched goes whole.
    fn rub(&mut self, to: usize) {
        let mut range = self.cursor.min(to)..self.cursor.max(to);
        if range.is_empty() {
            return;
        }
        for chip in &self.chips {
            if chip.bytes.start < range.end && range.start < chip.bytes.end {
                range = range.start.min(chip.bytes.start)..range.end.max(chip.bytes.end);
            }
        }
        self.replace(range, "", false, false);
    }

    /// The editing keys of a terminal (§26.8). A Mac sends Option with an arrow as an arrow with
    /// Alt, or with the bit of Super, or as Alt and the letter that a shell knows.
    pub(crate) fn chord(&mut self, key: KeyEvent) -> bool {
        use KeyCode::{Backspace, Char, Delete, End, Home, Left, Right};
        const OPTION: KeyModifiers = KeyModifiers::ALT
            .union(KeyModifiers::SUPER)
            .union(KeyModifiers::META);
        let held = key.modifiers - KeyModifiers::SHIFT;
        let code = match key.code {
            Char(c) => Char(c.to_ascii_lowercase()),
            code => code,
        };
        let option = !held.is_empty() && OPTION.contains(held);
        match code {
            Char('a') if held == KeyModifiers::CONTROL => self.cursor = self.edge(false),
            Char('e') if held == KeyModifiers::CONTROL => self.cursor = self.edge(true),
            Home if held.is_empty() => self.cursor = self.edge(false),
            End if held.is_empty() => self.cursor = self.edge(true),
            Char('w') if held == KeyModifiers::CONTROL => self.rub(self.word(false, true)),
            Char('u') if held == KeyModifiers::CONTROL => self.rub(self.edge(false)),
            Char('k') if held == KeyModifiers::CONTROL => {
                let end = self.edge(true);
                // At the end of a line it takes the line break.
                let at_end = end == self.cursor;
                self.rub(if at_end {
                    step(&self.text, end, true)
                } else {
                    end
                });
            }
            Char('z') if held == KeyModifiers::CONTROL => self.undo(),
            // Some terminals send this for Backspace.
            Char('h') if held == KeyModifiers::CONTROL => return self.key(Backspace, 1),
            Left | Char('b') if option => self.cursor = self.word(false, false),
            Right | Char('f') if option => self.cursor = self.word(true, false),
            Backspace if option => self.rub(self.word(false, false)),
            Delete | Char('d') if option => self.rub(self.word(true, false)),
            _ => return false,
        }
        self.preferred_column = None;
        true
    }

    fn line_start(&self, byte: usize) -> usize {
        self.text[..byte].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self, byte: usize) -> usize {
        self.text[byte..]
            .find('\n')
            .map_or(self.text.len(), |i| byte + i)
    }

    fn vertical(&mut self, up: bool, count: usize) {
        let mut start = self.line_start(self.cursor);
        let target = *self
            .preferred_column
            .get_or_insert_with(|| width(&self.text[start..self.cursor]));
        for _ in 0..count {
            if up {
                if start == 0 {
                    break;
                }
                start = self.line_start(start - 1);
            } else {
                let end = self.line_end(start);
                if end == self.text.len() {
                    break;
                }
                start = end + 1;
            }
        }
        let line = &self.text[start..self.line_end(start)];
        let byte = positions(line)
            .take_while(|&(_, col)| col <= target)
            .last()
            .map_or(0, |(i, _)| i);
        self.cursor = start + byte;
    }

    /// Handle only editor keys. The caller owns Enter, shortcuts and focus changes.
    pub fn key(&mut self, key: KeyCode, page: usize) -> bool {
        use KeyCode::*;
        match key {
            Up | Down | PageUp | PageDown => {
                let count = if matches!(key, PageUp | PageDown) {
                    page.max(1)
                } else {
                    1
                };
                self.vertical(matches!(key, Up | PageUp), count);
                return true;
            }
            Home => self.cursor = self.line_start(self.cursor),
            End => self.cursor = self.line_end(self.cursor),
            Left | Right => self.cursor = step(&self.text, self.cursor, key == Right),
            Delete | Backspace => {
                let forward = key == Delete;
                let edge = step(&self.text, self.cursor, forward);
                let glyph = self.cursor.min(edge)..self.cursor.max(edge);
                // The caret moves over whole graphemes. When a chip edge is
                // inside this glyph, leave the adjacent typed bytes intact.
                let chip = self.chips.iter().find(|chip| {
                    if forward {
                        glyph.contains(&chip.bytes.start)
                    } else {
                        glyph.start < chip.bytes.end && chip.bytes.end <= glyph.end
                    }
                });
                let range = chip.map_or(glyph, |c| c.bytes.clone());
                self.replace(range, "", false, false);
            }
            _ => return false,
        }
        self.preferred_column = None;
        true
    }

    /// Take the caret out of a paste that is drawn as one chip.
    pub(crate) fn leave_chip(&mut self, forward: bool) {
        let inside = |c: &&PasteChip| c.bytes.start < self.cursor && self.cursor < c.bytes.end;
        if let Some(chip) = self.chips.iter().find(inside) {
            self.set_cursor(if forward {
                chip.bytes.end
            } else {
                chip.bytes.start
            });
        }
    }

    /// Keep a cell for the caret. Never start the visible line inside a wide glyph.
    pub fn viewport(&mut self, width_cells: usize, height: usize) -> Viewport {
        let row = self.text[..self.cursor].matches('\n').count();
        let start = self.line_start(self.cursor);
        let line = &self.text[start..self.line_end(self.cursor)];
        let (mut column, mut line_width) = (0, 0);
        for (byte, col) in positions(line) {
            if start + byte <= self.cursor {
                column = col;
            }
            line_width = col;
        }
        // Clicking text already in view must not shift the next drag event's hit.
        let span = width_cells.saturating_sub(1);
        let target = self.left.clamp(
            column.saturating_sub(span),
            column.min(line_width.saturating_sub(span)),
        );
        self.left = if target == 0 {
            0
        } else {
            positions(line)
                .find(|&(_, col)| col >= target)
                .map_or(column, |(_, col)| col)
        };
        let min_top = row.saturating_sub(height.saturating_sub(1));
        let lines = row + 1 + self.text[self.cursor..].matches('\n').count();
        self.top = self
            .top
            .clamp(min_top, row.min(lines.saturating_sub(height)));
        Viewport {
            top: self.top,
            left: self.left,
            row,
            column,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyCode::*;

    #[test]
    fn committed_scalars_join_and_move_as_one_grapheme() {
        let mut draft = Editor::default();
        let parts = ["한", "A", "각", "e\u{301}", "👩🏽‍💻", "🇰🇷", "글"];
        let source = parts.concat();
        for c in source.chars() {
            assert!(draft.insert(&c.to_string()));
        }
        let mut end = source.len();
        for glyph in parts.into_iter().rev() {
            let start = end - glyph.len();
            for hit in start..end {
                draft.set_cursor(hit);
                assert_eq!(draft.cursor(), start);
            }
            draft.key(Right, 1);
            assert_eq!(draft.cursor(), end);
            draft.key(Left, 1);
            assert_eq!(draft.cursor(), start);
            draft.key(Right, 1);
            draft.key(Backspace, 1);
            assert_eq!(draft.text(), &source[..start]);
            end = start;
        }
        draft.set_cursor(usize::MAX);
        assert_eq!(draft.cursor(), 0);
        assert!(!draft.key(Enter, 1));
    }

    fn press(draft: &mut Editor, code: KeyCode, with: KeyModifiers) {
        assert!(draft.chord(KeyEvent::new(code, with)));
    }

    fn ctrl(draft: &mut Editor, c: char) {
        press(draft, Char(c), KeyModifiers::CONTROL);
    }

    /// Whatever was done, undo leads back through it to the empty draft.
    #[test]
    fn undo_goes_back_through_every_kind_of_change() {
        let mut draft = Editor::default();
        let mut seen = vec![(String::new(), 0, 0)];
        let now = |d: &Editor| (d.text().to_owned(), d.cursor(), d.chips().len());
        let steps: [fn(&mut Editor); 9] = [
            |d| assert!(d.insert("한")),
            |d| assert!(d.paste("첫\n둘", false)),
            |d| press(d, Backspace, KeyModifiers::ALT),
            |d| assert!(d.paste("셋\n넷", false)),
            |d| assert!(d.insert("\n")),
            |d| assert!(d.insert("긴 글")),
            |d| ctrl(d, 'u'),
            |d| ctrl(d, 'w'),
            |d| assert!(d.set("새 글")),
        ];
        for step in steps {
            step(&mut draft);
            seen.push(now(&draft));
        }
        assert_eq!(seen.pop().unwrap().0, "새 글");
        while let Some(before) = seen.pop() {
            ctrl(&mut draft, 'z');
            assert_eq!(now(&draft), before);
        }
        ctrl(&mut draft, 'z');
        assert_eq!(draft.text(), "");
    }

    #[test]
    fn letters_are_undone_by_the_word_and_rubbed_letters_together() {
        let mut draft = Editor::default();
        for c in "새 \u{1112}\u{1161}\u{11ab}글".chars() {
            draft.insert(&c.to_string());
        }
        ctrl(&mut draft, 'z');
        assert_eq!(draft.text(), "새 ");
        draft.insert("가");
        draft.insert("나");
        draft.key(Backspace, 1);
        ctrl(&mut draft, 'h');
        draft.key(Backspace, 1);
        assert_eq!(draft.text(), "새");
        ctrl(&mut draft, 'z');
        assert_eq!((draft.text(), draft.cursor()), ("새 가나", "새 가나".len()));
        ctrl(&mut draft, 'z');
        assert_eq!(draft.text(), "새 ");
    }

    #[test]
    fn a_word_ends_at_a_blank_a_mark_and_a_paste_and_never_inside_a_letter() {
        let family = "👩\u{200d}👩\u{200d}👧";
        let mut draft = Editor::default();
        draft.insert(&format!("e\u{301}a, 한글{family} \u{1112}\u{1161}\u{11ab}"));
        draft.paste("둘\n셋", false);
        draft.insert("끝");
        let text = draft.text().to_owned();
        let places = ["끝", "둘", "\u{1112}", family, "한", ",", "e"];
        for place in places {
            press(&mut draft, Left, KeyModifiers::ALT);
            assert_eq!(draft.cursor(), text.find(place).unwrap(), "{place}");
        }
        press(&mut draft, Left, KeyModifiers::ALT);
        assert_eq!(draft.cursor(), 0);
        for place in [",", " 한", family, " \u{1112}", "둘", "끝"] {
            press(&mut draft, Right, KeyModifiers::ALT);
            assert_eq!(draft.cursor(), text.find(place).unwrap(), "{place}");
        }
        // To the last blank, whatever is between.
        ctrl(&mut draft, 'w');
        assert!(draft.text().ends_with("\u{11ab}끝") && draft.chips().is_empty());
        ctrl(&mut draft, 'w');
        ctrl(&mut draft, 'w');
        assert_eq!(draft.text(), "e\u{301}a, 끝");
    }

    #[test]
    fn a_line_ends_where_it_is_drawn() {
        let mut draft = Editor::default();
        draft.insert("위\n앞 ");
        draft.paste("둘\n셋", false);
        draft.insert(" 뒤\n아래");
        draft.set_cursor("위\n앞 둘\n셋 ".len());
        ctrl(&mut draft, 'a');
        assert_eq!(draft.cursor(), "위\n".len());
        press(&mut draft, End, KeyModifiers::NONE);
        assert_eq!(draft.cursor(), "위\n앞 둘\n셋 뒤".len());
        ctrl(&mut draft, 'u');
        assert_eq!(draft.text(), "위\n\n아래");
        ctrl(&mut draft, 'k');
        ctrl(&mut draft, 'k');
        assert_eq!(draft.text(), "위\n");
        ctrl(&mut draft, 'k');
        ctrl(&mut draft, 'u');
        assert_eq!(draft.text(), "위\n");
    }

    #[test]
    fn removing_a_newline_or_inserting_a_joiner_can_fuse_neighbors() {
        let mut draft = Editor::default();
        draft.insert("e\n\u{301}한");
        draft.set_cursor(1);
        draft.key(Delete, 1);
        assert_eq!(draft.cursor(), "e\u{301}".len());
        draft.key(Backspace, 1);
        assert_eq!(draft.text(), "한");
        draft.clear();
        draft.insert("👩💻x");
        draft.set_cursor("👩".len());
        draft.insert("\u{200d}");
        assert_eq!(draft.cursor(), "👩‍💻".len());
        draft.key(Left, 1);
        draft.key(Delete, 1);
        assert_eq!(draft.text(), "x");
    }

    #[test]
    fn vertical_navigation_keeps_the_preferred_cell_across_short_lines() {
        let mut draft = Editor::default();
        draft.insert("a\t가\nX\n한글👩‍💻\n");
        draft.key(PageUp, 3);
        draft.key(End, 1);
        assert_eq!(draft.viewport(8, 2).column, 6);
        draft.key(Down, 1);
        assert_eq!(draft.viewport(8, 2).column, 1);
        draft.key(Down, 1);
        assert_eq!(
            draft.viewport(8, 2),
            Viewport {
                top: 1,
                left: 0,
                row: 2,
                column: 6
            }
        );
        draft.key(Home, 1);
        draft.key(PageDown, usize::MAX);
        assert_eq!(draft.cursor(), draft.text().len());
        draft.key(Up, 1);
        assert_eq!(draft.cursor(), "a\t가\nX\n".len());
        assert_eq!(draft.viewport(0, 0).top, 2);
        assert_eq!(draft.viewport(80, 8).top, 0);
    }

    #[test]
    fn clicking_inside_the_view_keeps_the_drag_anchor_stable() {
        let mut draft = Editor::default();
        draft.insert("한글 문장입니다");
        let left = draft.viewport(9, 1).left;
        assert!(left > 0);
        draft.set_cursor("한글 문장".len());
        assert_eq!(draft.viewport(9, 1).left, left);
        assert_eq!(draft.viewport(80, 1).left, 0);
    }

    #[test]
    fn long_wide_draft_scrolls_by_whole_glyphs_and_rejects_overflow_atomically() {
        let mut draft = Editor::default();
        let source = "한".repeat(MAX_BYTES / 3);
        assert!(draft.paste(&source, false));
        let view = draft.viewport(40, 1);
        assert_eq!(view.column, (MAX_BYTES / 3) * 2);
        assert_eq!(view.left, view.column - 38);
        assert_eq!(draft.viewport(usize::MAX, 2).left, 0);
        assert!(!draft.insert("글"));
        assert_eq!(draft.text(), source);
        assert_eq!(draft.cursor(), source.len());
        assert_eq!(draft.chips()[0].bytes, 0..source.len());
        draft.key(Backspace, 1);
        assert_eq!(draft.text(), "");
        assert!(draft.paste(&"a".repeat(MAX_BYTES), false));
        assert!(!draft.paste("\n", false));
    }

    #[test]
    fn chips_track_edits_on_either_side_and_expand_on_an_inside_edit() {
        let mut draft = Editor::default();
        draft.paste(&"한".repeat(300), false);
        assert!(draft.chips().is_empty());
        draft.clear();
        draft.paste("a\n나", false);
        draft.set_cursor(0);
        draft.paste("[REDACTED]", true);
        assert!(draft.chips()[0].redacted);
        assert_eq!(draft.chips()[1].lines, 2);
        assert_eq!(&draft.text()[draft.chips()[1].bytes.clone()], "a\n나");
        draft.key(Backspace, 1);
        assert_eq!(draft.text(), "a\n나");
        draft.key(Right, 1);
        draft.insert("!");
        assert_eq!(draft.text(), "a!\n나");
        assert!(draft.chips().is_empty());
        draft.paste("문\n장", false);
        draft.set_cursor(2);
        draft.key(Delete, 1);
        assert_eq!(draft.text(), "a!\n나");
    }

    #[test]
    fn external_editor_selects_the_nearest_chip_by_grapheme_and_ties_go_left() {
        let mut draft = Editor::default();
        assert_eq!(draft.current_paste(), None);
        draft.paste("A\n", false);
        draft.insert("한국a");
        draft.paste("B\n", false);
        draft.paste("C\n", false);
        let left = draft.chips()[0].bytes.clone();
        let middle = draft.chips()[1].bytes.clone();
        let right = draft.chips()[2].bytes.clone();
        for (cursor, expected) in [
            (left.start, &left),
            (left.end, &left),
            ("A\n한".len(), &left),
            ("A\n한국".len(), &middle),
            (middle.start, &middle),
            (middle.end, &middle),
            (right.end, &right),
        ] {
            draft.set_cursor(cursor);
            assert_eq!(draft.current_paste().as_ref(), Some(expected));
        }
        draft.set_cursor("A\n한국".len());
        draft.key(Backspace, 1);
        assert_eq!(draft.current_paste().as_ref(), Some(&left));
    }

    #[test]
    fn external_edit_preserves_other_chips_and_the_cursor_in_the_suffix() {
        let mut draft = Editor::default();
        draft.paste("앞\n칩", false);
        draft.insert(" ");
        draft.paste("옛\n글", false);
        draft.insert(" ");
        draft.paste("👩🏽‍💻\n끝", false);
        let target = draft.chips()[1].bytes.clone();
        draft.set_cursor(draft.text().len() - "끝".len());
        assert_eq!(
            draft.edit_paste(target.clone(), "옛\r\n글"),
            Ok((false, false))
        );
        assert_eq!(draft.chips().len(), 3);
        assert_eq!(draft.cursor(), draft.text().len() - "끝".len());
        assert_eq!(
            draft.edit_paste(target, "\x1b[31m새 글\x1b[m"),
            Ok((true, false))
        );
        assert_eq!(draft.text(), "앞\n칩 새 글 👩🏽‍💻\n끝");
        assert_eq!(draft.cursor(), draft.text().len() - "끝".len());
        let contents = draft
            .chips()
            .iter()
            .map(|c| &draft.text()[c.bytes.clone()])
            .collect::<Vec<_>>();
        assert_eq!(contents, ["앞\n칩", "👩🏽‍💻\n끝"]);
    }

    #[test]
    fn a_paste_owns_only_its_bytes_when_it_joins_a_neighboring_grapheme() {
        for (left, pasted, right) in [
            ("e", "\u{301}\nB", ""),
            ("ᄀ", "ᅡ\n끝", ""),
            ("", "A\ne", "\u{301}"),
            ("e", "\u{301}\n👩\u{200d}", "💻"),
        ] {
            let mut draft = Editor::default();
            draft.insert(&format!("{left}{right}"));
            draft.set_cursor(left.len());
            assert_eq!(draft.insert_paste(pasted, true), Ok(false));
            let range = left.len()..left.len() + pasted.len();
            assert_eq!(draft.current_paste(), Some(range.clone()));
            assert_eq!(&draft.text()[range.clone()], pasted);
            assert!(boundary(draft.text(), draft.cursor()));
            draft.key(Backspace, 1);
            assert_eq!(draft.text(), format!("{left}{right}"));
            assert!(draft.chips().is_empty());
            assert!(boundary(draft.text(), draft.cursor()));
        }
    }

    #[test]
    fn editing_a_joined_chip_preserves_the_surrounding_text() {
        let mut draft = Editor::default();
        draft.insert("e");
        draft.insert_paste("\u{301}\nB", true).unwrap();
        draft.insert("!");
        let range = draft.current_paste().unwrap();
        assert_eq!(draft.edit_paste(range, "new\nlines"), Ok((true, false)));
        assert_eq!(draft.text(), "enew\nlines!");
        assert_eq!(draft.cursor(), draft.text().len());
    }

    #[test]
    fn deleting_a_chip_can_join_graphemes_and_reusing_its_old_range_is_rejected() {
        let mut draft = Editor::default();
        draft.insert("e");
        draft.paste("\n칩\n", false);
        draft.insert("\u{301}");
        let target = draft.chips()[0].bytes.clone();
        assert_eq!(draft.edit_paste(target.clone(), ""), Ok((true, false)));
        assert_eq!(draft.text(), "e\u{301}");
        assert_eq!(draft.cursor(), draft.text().len());
        assert!(draft.chips().is_empty());
        assert_eq!(draft.edit_paste(target, "stale"), Err(()));
        assert_eq!(draft.edit_paste(1..2, "mid-scalar"), Err(()));
        assert_eq!(draft.edit_paste(0..usize::MAX, "past end"), Err(()));
        assert_eq!(draft.text(), "e\u{301}");
    }

    #[test]
    fn an_external_save_masks_a_credential_spanning_both_chip_edges() {
        let mut draft = Editor::default();
        draft.paste("설명\n한글", false);
        draft.insert(" sk-proj-");
        draft.paste("수정\n대상", false);
        draft.insert("tail끝");
        let target = draft.chips()[1].bytes.clone();
        assert_eq!(draft.edit_paste(target, &"a".repeat(20)), Ok((true, true)));
        assert_eq!(draft.text(), "설명\n한글 [REDACTED]끝");
        assert_eq!(draft.cursor(), draft.text().len());
        assert_eq!(draft.chips().len(), 2);
        let masked = &draft.chips()[1];
        assert!(masked.redacted);
        assert_eq!(&draft.text()[masked.bytes.clone()], "[REDACTED]");
    }

    #[test]
    fn editing_a_chip_keeps_a_caret_in_the_masked_tail_outside_the_placeholder() {
        let mut draft = Editor::default();
        draft.paste("old\n", false);
        draft.insert("abcdefghijklmnop 끝");
        draft.set_cursor("old\nabcde".len());
        let chip = draft.current_paste().unwrap();
        assert_eq!(draft.edit_paste(chip, "Bearer "), Ok((true, true)));
        assert_eq!(draft.text(), "Bearer [REDACTED] 끝");
        assert_eq!(draft.cursor(), draft.chips()[0].bytes.end);
        draft.key(Backspace, 1);
        assert_eq!(draft.text(), " 끝");
    }

    #[test]
    fn editing_or_pasting_preserves_chips_between_the_caret_and_an_unrelated_secret() {
        let separate = format!("Bearer {} ", "test".repeat(5));
        let prior_chip = "남겨둘\n칩";
        for external in [false, true] {
            for masked in [false, true] {
                let mut draft = Editor::default();
                draft.insert(&separate);
                draft.paste(prior_chip, false);
                draft.insert(" ");
                let prefix = draft.text().to_owned();
                let saved = if masked {
                    format!("ghp_{}", "mock".repeat(5))
                } else {
                    "새\n내용".into()
                };
                if external {
                    draft.paste("바꿀\n칩", false);
                    let target = draft.current_paste().unwrap();
                    assert_eq!(draft.edit_paste(target, &saved), Ok((true, masked)));
                } else {
                    assert_eq!(draft.insert_paste(&saved, true), Ok(masked));
                }
                assert_eq!(draft.chips().len(), 2);
                assert_eq!(draft.chips()[1].redacted, masked);
                assert_eq!(
                    &draft.text()[draft.chips()[1].bytes.clone()],
                    if masked { "[REDACTED]" } else { &saved }
                );
                draft.key(Backspace, 1);
                assert_eq!(draft.text(), prefix);
                assert_eq!(&draft.text()[draft.chips()[0].bytes.clone()], prior_chip);
            }
        }
    }

    #[test]
    fn oversized_saves_leave_the_original_chip_and_cursor_intact() {
        let mut draft = Editor::default();
        draft.insert("앞");
        draft.paste("이전\n칩", false);
        let target = draft.chips()[0].bytes.clone();
        draft.set_cursor(0);
        for saved in ["\0".repeat(MAX_BYTES + 1), "a".repeat(MAX_BYTES)] {
            assert_eq!(draft.edit_paste(target.clone(), &saved), Err(()));
            assert_eq!(draft.text(), "앞이전\n칩");
            assert_eq!(draft.chips()[0].bytes, target);
            assert_eq!(draft.cursor(), 0);
        }
    }

    #[test]
    fn submission_masks_multiple_values_separately_from_a_multiline_paste() {
        let mut draft = Editor::default();
        draft.insert(&format!("Bearer {} ", "test".repeat(5)));
        draft.paste("한글\n칩", false);
        draft.insert(&format!(" ghp_{} 끝", "mock".repeat(5)));
        draft.set_cursor(draft.chips()[0].bytes.end);
        assert_eq!(draft.mask_before_submit(), Ok(true));
        assert_eq!(draft.text(), "Bearer [REDACTED] 한글\n칩 [REDACTED] 끝");
        assert_eq!(draft.cursor(), "Bearer [REDACTED] 한글\n칩".len());
        assert_eq!(draft.chips().len(), 3);
        assert!(draft.chips()[0].redacted && draft.chips()[2].redacted);
        assert!(!draft.chips()[1].redacted);
        assert_eq!(draft.chips()[1].lines, 2);
        assert_eq!(draft.mask_before_submit(), Ok(false));
        draft.key(Backspace, 1);
        assert_eq!(draft.text(), "Bearer [REDACTED]  [REDACTED] 끝");
        draft.set_cursor(draft.chips()[0].bytes.end);
        draft.key(Backspace, 1);
        assert_eq!(draft.text(), "Bearer   [REDACTED] 끝");
    }

    #[test]
    fn a_growing_submission_mask_cannot_discard_a_full_draft() {
        let mut draft = Editor::default();
        draft.paste("칩\n", false);
        draft.insert("password=12345678 ");
        draft.insert(&" ".repeat(MAX_BYTES - draft.text().len()));
        let original = draft.text().to_owned();
        let chip = draft.chips()[0].bytes.clone();
        assert_eq!(draft.mask_before_submit(), Err(()));
        assert_eq!(draft.text(), original);
        assert_eq!(draft.cursor(), MAX_BYTES);
        assert_eq!(draft.chips()[0].bytes, chip);
    }
}
