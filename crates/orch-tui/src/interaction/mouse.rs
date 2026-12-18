//! Map terminal cells to complete graphemes in the plain source, never to rendered labels.
use super::{Focus, editor::cell_width, paste::plain};
use crossterm::event::{KeyCode, MouseButton::Left, MouseEvent, MouseEventKind};
use std::ops::Range;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

/// The content area, excluding borders and padding. Coordinates are zero-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    fn contains(self, x: u16, y: u16) -> bool {
        x >= self.x && y >= self.y && x - self.x < self.width && y - self.y < self.height
    }
}

struct Pane {
    focus: Focus,
    area: Rect,
    text: String,
    rows: Vec<Range<usize>>,
    top: usize,
    left: usize,
    wrapped: bool,
}

impl Pane {
    fn last_page(&self) -> usize {
        self.rows
            .len()
            .saturating_sub(usize::from(self.area.height))
    }

    fn hit(&self, x: u16, y: u16) -> Range<usize> {
        let line = self.top + usize::from(y - self.area.y);
        let Some(row) = self.rows.get(line) else {
            return self.text.len()..self.text.len();
        };
        let column = self.left.saturating_add(usize::from(x - self.area.x));
        let mut col = 0;
        for (index, glyph) in self.text[row.clone()].grapheme_indices(true) {
            col += cell_width(glyph, col);
            if col > column {
                let start = row.start + index;
                return start..start + glyph.len();
            }
        }
        row.end..row.end
    }
}

// Soft wraps add no bytes. Hard line breaks remain between consecutive source ranges.
fn lines(text: &str, width: Option<usize>) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let (mut start, mut col) = (0, 0);
    for (index, glyph) in text.grapheme_indices(true) {
        if glyph == "\n" {
            rows.push(start..index);
            start = index + 1;
            col = 0;
        } else {
            let mut cells = cell_width(glyph, col);
            if col > 0 && width.is_some_and(|limit| col + cells > limit) {
                rows.push(start..index);
                start = index;
                col = 0;
                cells = cell_width(glyph, col);
            }
            col += cells;
        }
    }
    rows.push(start..text.len());
    rows
}

#[derive(Default)]
pub struct Mouse {
    size: Option<(u16, u16)>,
    panes: Vec<Pane>,
    anchor: Option<(Focus, Range<usize>)>,
    last_press: Option<(Instant, Focus, u16, u16)>,
    keep_editor_view: bool,
    selection: Option<(Focus, Range<usize>)>,
}

impl Mouse {
    fn pane(&self, focus: Focus) -> Option<&Pane> {
        self.panes.iter().find(|p| p.focus == focus)
    }

    pub fn offset(&self, focus: Focus) -> usize {
        self.pane(focus).map_or(0, |p| p.top)
    }

    pub fn text(&self, focus: Focus) -> Option<&str> {
        self.pane(focus).map(|p| p.text.as_str())
    }

    /// Visual rows (including soft wraps), indexed into the same text as selection().
    pub fn rows(&self, focus: Focus) -> &[Range<usize>] {
        self.pane(focus).map_or(&[], |p| &p.rows)
    }

    pub fn selection(&self) -> Option<(Focus, Range<usize>)> {
        self.selection.clone()
    }

    pub fn selected(&self) -> Option<&str> {
        let (focus, range) = self.selection.as_ref()?;
        self.text(*focus)?.get(range.clone())
    }

    pub fn clear_selection(&mut self) -> bool {
        self.cancel_gesture();
        self.selection.take().is_some()
    }

    /// Stop tracking a partial drag or double click without losing selected text.
    pub fn cancel_gesture(&mut self) {
        self.anchor = None;
        self.last_press = None;
        self.keep_editor_view = false;
    }

    /// A capture change breaks a drag or double click, but must not move the
    /// displayed text to the new caret until the user navigates or edits.
    pub(super) fn cancel_for_capture(&mut self) {
        let keep = self.editor_gesture_view().is_some();
        self.cancel_gesture();
        self.keep_editor_view = keep;
    }

    /// Suppress hits on old geometry until the next layout, retaining source and offsets.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.cancel_gesture();
        self.size = Some((cols, rows));
        for pane in &mut self.panes {
            pane.area.width = 0;
        }
    }

    fn gesturing_in(&self, focus: Focus) -> bool {
        self.last_press.is_some_and(|(_, f, ..)| f == focus)
            || self.anchor.as_ref().is_some_and(|a| a.0 == focus)
    }

    /// Pin both offsets between press and drag, and between clicks of a double click.
    /// Moving the caret across lines can otherwise snap the left edge to a new glyph.
    pub(super) fn editor_gesture_view(&self) -> Option<(usize, usize)> {
        self.pane(Focus::Input)
            .filter(|_| self.keep_editor_view || self.gesturing_in(Focus::Input))
            .map(|p| (p.top, p.left))
    }

    fn cancel_in(&mut self, focus: Focus) {
        if self.gesturing_in(focus) || (focus == Focus::Input && self.keep_editor_view) {
            self.cancel_gesture();
        }
    }

    pub fn remove_region(&mut self, focus: Focus) {
        self.cancel_in(focus);
        self.panes.retain(|pane| pane.focus != focus);
        if self.selection.as_ref().is_some_and(|s| s.0 == focus) {
            self.selection = None;
        }
    }

    /// Register a non-overlapping pane. Tail-following resumes when scrolled to the end.
    pub fn set_region(&mut self, focus: Focus, area: Rect, text: &str, follow_tail: bool) {
        self.update(focus, area, text, follow_tail, None);
    }

    /// An editor scrolls horizontally instead of wrapping. Offsets are rows and cells.
    pub fn set_editor(&mut self, area: Rect, text: &str, top: usize, left: usize) {
        self.update(Focus::Input, area, text, false, Some((top, left)));
    }

    fn update(
        &mut self,
        focus: Focus,
        mut area: Rect,
        text: &str,
        follow: bool,
        view: Option<(usize, usize)>,
    ) {
        if let Some((cols, rows)) = self.size {
            area.width = area.width.min(cols.saturating_sub(area.x));
            area.height = area.height.min(rows.saturating_sub(area.y));
        }
        let old = self.panes.iter().find(|p| p.focus == focus);
        // A redraw of the same cleaned text must not cancel an in-progress drag.
        let cleaned = old.is_none_or(|p| p.text != text).then(|| plain(text));
        let source = cleaned.as_deref().unwrap_or(text);
        let changed = old.is_none_or(|p| p.text != source);
        // A complete new line cannot join the last selected grapheme. A bare
        // prefix match would also accept combining marks or a ZWJ continuation.
        let appended = focus == Focus::LivePeek
            && changed
            && old.is_some_and(|p| {
                source
                    .strip_prefix(p.text.as_str())
                    .is_some_and(|suffix| p.text.ends_with('\n') || suffix.starts_with('\n'))
            });
        if changed && !appended && self.selection.as_ref().is_some_and(|s| s.0 == focus) {
            self.selection = None;
        }
        if area.width == 0 || area.height == 0 {
            // Collapsing a pane invalidates coordinates, not its selected bytes.
            self.cancel_in(focus);
            if let Some(pane) = self.panes.iter_mut().find(|p| p.focus == focus) {
                pane.area.width = 0;
            }
            return;
        }

        let wrapped = view.is_none();
        let (mut top, left) = view.unwrap_or((self.offset(focus), 0));
        if !changed
            && old.is_some_and(|p| {
                p.area == area && p.wrapped == wrapped && p.top == top && p.left == left
            })
        {
            return;
        }
        let at_end = old.is_none_or(|p| p.top == p.last_page());
        let anchor = old.and_then(|p| p.rows.get(p.top)).map_or(0, |r| r.start);
        let text = cleaned.unwrap_or_else(|| text.to_owned());
        let rows = lines(&text, wrapped.then_some(usize::from(area.width)));
        let end = rows.len().saturating_sub(usize::from(area.height));
        if follow && at_end {
            top = end;
        } else if wrapped && (!changed || appended) {
            top = rows
                .partition_point(|r| r.start <= anchor)
                .saturating_sub(1);
        }
        let pane = Pane {
            focus,
            area,
            text,
            rows,
            top: top.min(end),
            left,
            wrapped,
        };
        if let Some(old) = self.panes.iter_mut().find(|p| p.focus == focus) {
            let stable = appended && old.area == area && old.top == pane.top;
            *old = pane;
            if !stable {
                self.cancel_in(focus);
            }
        } else {
            self.panes.push(pane);
        }
    }

    pub fn scroll_key(&mut self, focus: Focus, key: KeyCode) {
        let Some(pane) = self.panes.iter_mut().find(|p| p.focus == focus) else {
            return;
        };
        let height = usize::from(pane.area.height);
        let end = pane.last_page();
        pane.top = match key {
            KeyCode::Home => 0,
            KeyCode::End => end,
            KeyCode::PageUp => pane.top.saturating_sub(height),
            KeyCode::PageDown => (pane.top + height).min(end),
            KeyCode::Up => pane.top.saturating_sub(1),
            KeyCode::Down => (pane.top + 1).min(end),
            _ => return,
        };
        self.cancel_gesture();
    }

    /// Only a left press requests focus. Wheel, drag and release never activate a row.
    pub fn handle(&mut self, event: MouseEvent, now: Instant) -> Option<(Focus, usize)> {
        use MouseEventKind::*;
        if !event.modifiers.is_empty() {
            self.cancel_gesture();
            return None;
        }
        if event.kind == Up(Left) {
            // Keep the selected glyphs under the same cells after the drag ends.
            if self.anchor.as_ref().is_some_and(|a| a.0 == Focus::Input) {
                self.keep_editor_view = true;
            }
            self.anchor = None;
            return None;
        }
        let (x, y) = (event.column, event.row);
        let Some(pane) = self.panes.iter().find(|p| p.area.contains(x, y)) else {
            if event.kind == Down(Left) {
                self.clear_selection();
            }
            return None;
        };
        let focus = pane.focus;
        match event.kind {
            Down(Left) => {
                let hit = pane.hit(x, y);
                let start = hit.start;
                let double = self.anchor.is_none()
                    && self.last_press.is_some_and(|(then, f, col, row)| {
                        (focus, x, y) == (f, col, row)
                            && now
                                .checked_duration_since(then)
                                .is_some_and(|d| d <= Duration::from_millis(400))
                    });
                let len = pane.text.len();
                self.clear_selection();
                if double {
                    self.selection = (len > 0).then_some((focus, 0..len));
                } else {
                    self.last_press = Some((now, focus, x, y));
                    self.anchor = Some((focus, hit));
                }
                return Some((focus, start));
            }
            Drag(Left) => {
                let (source, anchor) = self.anchor.as_ref()?;
                if *source == focus {
                    let hit = pane.hit(x, y);
                    let range = anchor.start.min(hit.start)..anchor.end.max(hit.end);
                    self.selection = (!range.is_empty()).then_some((focus, range));
                    self.last_press = None;
                }
            }
            ScrollUp => self.scroll_key(focus, KeyCode::Up),
            ScrollDown => self.scroll_key(focus, KeyCode::Down),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyModifiers, MouseEventKind::*};

    const AREA: Rect = Rect {
        x: 4,
        y: 2,
        width: 5,
        height: 3,
    };

    fn event(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: AREA.x + x,
            row: AREA.y + y,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn drag_is_inclusive_in_both_directions_and_preserves_only_real_line_breaks() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        let text = "a한글👩‍💻e\u{301}\n나b";
        mouse.set_region(Focus::Todo, AREA, text, false);
        let rows: Vec<_> = mouse
            .rows(Focus::Todo)
            .iter()
            .map(|r| &text[r.clone()])
            .collect();
        assert_eq!(rows, ["a한글", "👩‍💻e\u{301}", "나b"]);
        for x in [1, 2] {
            assert_eq!(
                mouse.handle(event(Down(Left), x, 0), now),
                Some((Focus::Todo, 1))
            );
            mouse.handle(event(Drag(Left), 1, 1), now);
            assert_eq!(mouse.selected(), Some("한글👩‍💻"));
            mouse.handle(event(Drag(Left), 2, 1), now);
            assert_eq!(mouse.selected(), Some("한글👩‍💻e\u{301}"));
            mouse.handle(event(Down(Left), 0, 2), now);
            mouse.handle(event(Drag(Left), x, 0), now);
            assert_eq!(mouse.selected(), Some("한글👩‍💻e\u{301}\n나"));
            mouse.handle(event(Up(Left), x, 0), now);
            assert!(mouse.clear_selection());
            assert!(!mouse.clear_selection());
        }
    }

    #[test]
    fn double_click_targets_one_clean_source_and_stale_text_loses_selection() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        let first = event(Down(Left), 3, 0);
        mouse.set_region(Focus::Cards, AREA, "\x1b[31m가\t나\n1\n2\n3", false);
        for e in [first, event(Up(Left), 3, 0)] {
            mouse.handle(e, now);
        }
        let later = now + Duration::from_millis(401);
        mouse.handle(first, later);
        assert_eq!(mouse.selected(), None);
        mouse.handle(event(Up(Left), 3, 0), later);
        mouse.set_region(Focus::Cards, AREA, "\x1b[31m가\t나\n1\n2\n3", false);
        mouse.handle(first, later + Duration::from_millis(200));
        assert_eq!(mouse.selected(), Some("가\t나\n1\n2\n3"));
        mouse.cancel_gesture();
        mouse.set_region(Focus::Cards, AREA, "다른 카드", false);
        assert_eq!(mouse.selected(), None);
        mouse.handle(first, now);
        mouse.set_region(Focus::Cards, AREA, "새 카드", false);
        mouse.handle(event(Drag(Left), 1, 0), now);
        assert_eq!(mouse.selected(), None);
    }

    #[test]
    fn live_peek_keeps_the_selected_bytes_only_when_whole_lines_are_appended() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        for changed in ["한e\u{301}\n새 줄", "달라짐\n새 줄"] {
            mouse.set_region(Focus::LivePeek, AREA, "한e", true);
            mouse.handle(event(Down(Left), 0, 0), now);
            mouse.handle(event(Drag(Left), 2, 0), now);
            mouse.handle(event(Up(Left), 2, 0), now);
            assert_eq!(mouse.selected(), Some("한e"));
            mouse.set_region(Focus::LivePeek, AREA, changed, true);
            assert_eq!(mouse.selected(), None);
        }
        mouse.set_region(Focus::LivePeek, AREA, "한글", true);
        mouse.handle(event(Down(Left), 1, 0), now);
        mouse.set_region(Focus::LivePeek, AREA, "한글\n1", true);
        mouse.handle(event(Drag(Left), 2, 0), now);
        mouse.handle(event(Up(Left), 2, 0), now);
        mouse.set_region(Focus::LivePeek, AREA, "한글\n1\n2\n3", true);
        assert_eq!(mouse.offset(Focus::LivePeek), 1);
        assert_eq!(mouse.selected(), Some("한글"));
    }

    #[test]
    fn editor_gestures_pin_the_view_through_redraws_until_invalidation() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        let area = Rect {
            width: 4,
            height: 2,
            ..AREA
        };
        let text = "앞\n한글가나\nabcdef";
        mouse.set_editor(area, text, 1, 3);
        let down = event(Down(Left), 1, 0);
        mouse.handle(down, now);
        let (top, left) = mouse.editor_gesture_view().unwrap();
        assert_eq!((top, left), (1, 3));
        mouse.set_editor(area, text, top, left);
        mouse.handle(event(Drag(Left), 3, 0), now);
        assert_eq!(mouse.editor_gesture_view(), Some((1, 3)));
        assert_eq!(mouse.selected(), Some("가나"));
        mouse.handle(event(Up(Left), 3, 0), now);
        assert_eq!(mouse.editor_gesture_view(), Some((1, 3)));

        mouse.handle(down, now);
        mouse.handle(event(Up(Left), 1, 0), now);
        assert_eq!(mouse.editor_gesture_view(), Some((1, 3)));
        mouse.handle(down, now);
        assert_eq!(mouse.selected(), Some(text));
        assert_eq!(mouse.editor_gesture_view(), None);
        mouse.set_editor(area, &format!("{text}\n추가"), 1, 3);
        assert_eq!(mouse.selected(), None);
        mouse.handle(down, now);
        mouse.resize(40, 20);
        assert_eq!(mouse.editor_gesture_view(), None);
    }

    #[test]
    fn capture_changes_break_the_gesture_but_keep_the_visible_editor_columns() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        mouse.set_editor(AREA, "앞\n한글가나\nabcdef\n끝", 1, 3);
        let down = event(Down(Left), 1, 0);
        mouse.handle(down, now);
        mouse.handle(event(Up(Left), 1, 0), now);
        for _ in 0..2 {
            mouse.cancel_for_capture();
            assert_eq!(mouse.editor_gesture_view(), Some((1, 3)));
        }
        mouse.handle(down, now);
        assert_eq!(mouse.selected(), None);
        mouse.cancel_for_capture();
        mouse.handle(event(Drag(Left), 3, 0), now);
        assert_eq!(mouse.selected(), None);
        mouse.clear_selection();
        assert_eq!(mouse.editor_gesture_view(), None);
    }

    #[test]
    fn paused_peek_keeps_its_first_visible_glyph_when_appending_during_resize() {
        let mut mouse = Mouse::default();
        let peek = Focus::LivePeek;
        let area = Rect {
            width: 4,
            height: 2,
            ..AREA
        };
        mouse.set_region(peek, area, "가나다라마바사아", true);
        mouse.scroll_key(peek, KeyCode::Up);
        assert_eq!(mouse.offset(peek), 1);
        mouse.resize(AREA.x + 2, AREA.y + 2);
        mouse.set_region(peek, area, "가나다라마바사아\n추가", true);
        assert_eq!(mouse.offset(peek), 2);
        assert_eq!(
            mouse.handle(event(Down(Left), 0, 0), Instant::now()),
            Some((peek, "가나".len()))
        );
    }

    #[test]
    fn collapsed_panes_retain_selection_only_while_the_source_is_still_valid() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        let focus = Focus::Cards;
        mouse.set_region(focus, AREA, "한글", false);
        mouse.handle(event(Down(Left), 0, 0), now);
        mouse.handle(event(Drag(Left), 3, 0), now);
        mouse.resize(0, 0);
        mouse.set_region(focus, AREA, "\x1b[31m한글", false);
        assert_eq!(mouse.selected(), Some("한글"));
        mouse.resize(80, 24);
        mouse.set_region(focus, AREA, "한글", false);
        assert_eq!(mouse.selected(), Some("한글"));
        mouse.resize(0, 0);
        mouse.set_region(focus, AREA, "새 글", false);
        assert_eq!(mouse.selected(), None);
    }

    #[test]
    fn independent_scroll_follows_only_at_the_bottom_and_clamps_to_new_content() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        let peek = Focus::LivePeek;
        let entries = "1\n2\n3\n4\n5";
        mouse.set_region(peek, AREA, entries, true);
        mouse.set_region(
            Focus::Todo,
            Rect {
                x: AREA.x + AREA.width,
                ..AREA
            },
            entries,
            false,
        );
        assert_eq!(mouse.offset(peek), 2);
        assert_eq!(mouse.handle(event(ScrollUp, 4, 0), now), None);
        mouse.handle(event(ScrollDown, 5, 0), now);
        mouse.set_region(peek, AREA, &format!("{entries}\n6"), true);
        assert_eq!((mouse.offset(peek), mouse.offset(Focus::Todo)), (1, 1));
        assert_eq!(mouse.handle(event(Down(Left), 0, 0), now), Some((peek, 2)));
        for (key, top) in [
            (KeyCode::PageUp, 0),
            (KeyCode::Down, 1),
            (KeyCode::PageDown, 3),
            (KeyCode::Home, 0),
            (KeyCode::End, 3),
        ] {
            mouse.scroll_key(peek, key);
            assert_eq!(mouse.offset(peek), top);
        }
        mouse.set_region(peek, AREA, &format!("{entries}\n6\n7"), true);
        assert_eq!(mouse.offset(peek), 4);
        mouse.set_region(peek, AREA, "1", true);
        assert_eq!((mouse.offset(peek), mouse.offset(Focus::Todo)), (0, 1));
    }

    #[test]
    fn reflow_keeps_source_selection_but_never_reuses_old_coordinates() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        let text = "가나다라마바사";
        mouse.set_region(Focus::Cards, AREA, text, false);
        mouse.scroll_key(Focus::Cards, KeyCode::Down);
        mouse.handle(event(Down(Left), 0, 0), now);
        mouse.handle(event(Drag(Left), 2, 0), now);
        assert_eq!(mouse.selected(), Some("다라"));
        mouse.resize(6, 4);
        mouse.handle(event(Drag(Left), 3, 1), now);
        assert_eq!(mouse.selected(), Some("다라"));
        assert_eq!(mouse.handle(event(ScrollDown, 0, 0), now), None);
        assert_eq!(mouse.offset(Focus::Cards), 1);
        mouse.set_region(Focus::Cards, AREA, text, false);
        assert_eq!(mouse.offset(Focus::Cards), 2);
        assert_eq!(mouse.selected(), Some("다라"));
        mouse.resize(0, 0);
        mouse.set_region(Focus::Cards, AREA, text, false);
        mouse.resize(6, 4);
        mouse.set_region(Focus::Cards, AREA, text, false);
        assert_eq!(mouse.offset(Focus::Cards), 2);
        assert_eq!(mouse.handle(event(Down(Left), 2, 0), now), None);
        assert_eq!(
            mouse.handle(event(Down(Left), 1, 0), now),
            Some((Focus::Cards, "가나".len()))
        );
        mouse.remove_region(Focus::Cards);
        assert_eq!(mouse.handle(event(Down(Left), 0, 0), now), None);
    }

    #[test]
    fn editor_offsets_track_tabs_and_ignore_native_selection_modifiers() {
        let mut mouse = Mouse::default();
        let now = Instant::now();
        let area = Rect { height: 1, ..AREA };
        let prefix = "start\n";
        let text = "start\n가\t나👩‍💻";
        mouse.set_editor(area, text, 1, 2);
        let mut click = event(Down(Left), 1, 0);
        click.modifiers = KeyModifiers::SHIFT;
        assert_eq!(mouse.handle(click, now), None);
        assert_eq!(
            mouse.handle(event(Down(Left), 1, 0), now),
            Some((Focus::Input, prefix.len() + "가".len()))
        );
        mouse.handle(event(Drag(Left), 3, 0), now);
        assert_eq!(mouse.selected(), Some("\t나"));
        mouse.handle(event(Up(Left), 12, 0), now);
        mouse.handle(event(Drag(Left), 4, 0), now);
        assert_eq!(mouse.selected(), Some("\t나"));
    }
}
