//! The home of a folder without a goal (DESIGN.md §25.1, §26.8): Nuri and a line that takes a
//! sentence at once.
//!
//! Nobody asked for this line, so on it a letter can also be meant as a key of the home. While it
//! is the only one on the line it is both: Enter, or for most a moment without another key, makes
//! it the key, and typing on makes it a letter. After `/` every letter is text.
use super::{
    HomePage, Operate, T, commands,
    draw::{count, mode_name, spare},
    intake::Compose,
    running,
};
use crate::{
    input::{Focus, dubeolsik},
    interaction::{Command, paste, shortcut},
    link::ForegroundFrame,
    maedeup::{
        facts::{self, Facts},
        mapping::{decide_order, notice},
        nuri::Nuri,
        theme::*,
    },
};
use orch_contract::Locale;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::Color,
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};
use std::time::{Duration, Instant};

/// How long a letter stands alone before it is the key.
const ALONE: Duration = Duration::from_secs(1);

/// The first words of the usual goals: their names, and what goes on the line.
const STARTS: [(T, T); 3] = [
    (T::StartFeature, T::FillFeature),
    (T::StartBug, T::FillBug),
    (T::StartTidy, T::FillTidy),
];

/// What the state of the line remembers besides its text.
#[derive(Default)]
pub(super) struct Typing {
    /// It opened by itself. `/` asks for it, and then its letters are only letters.
    pub unasked: bool,
    /// The key that the only letter on the line can be, and since when it stands there.
    alone: Option<(char, Instant)>,
    /// The quick start that was put on the line last.
    start: Option<usize>,
}

impl Typing {
    /// Whether the only letter on the line is still a key as well.
    pub(super) fn may_be_key(&self) -> bool {
        self.alone.is_some()
    }
}

fn fill(l: Locale, n: usize) -> String {
    format!("{} ", STARTS[n].1.text(l))
}

/// The quick start behind a number.
fn start(key: char) -> Option<usize> {
    let n = (key as usize).checked_sub('1' as usize)?;
    (n < STARTS.len()).then_some(n)
}

/// What this key does on the home without a goal.
fn meaning(key: char) -> Option<T> {
    use Command::{Briefings, Events, Help, Orchestration, PauseResume, Quit, Settings, StopMenu};
    if let Some(n) = start(key) {
        return Some(STARTS[n].0);
    }
    match shortcut(key) {
        Some(
            command @ (Briefings | Events | Help | Orchestration | PauseResume | Quit | Settings
            | StopMenu),
        ) => Some(commands::name(command)),
        _ => (key == 't').then_some(T::BlockersPage),
    }
}

/// Whether this key waits for its Enter. A pause asks the engine for something at once, leaving
/// takes the screen from a person who only thinks about the next letter, and a number can begin a
/// Korean sentence: its next letters come only once the input method has a whole syllable.
fn needs_enter(key: char) -> bool {
    matches!(key, 'p' | 'q') || start(key).is_some()
}

/// Whether this letter is no key of any home, so that a sentence began with it.
fn only_text(key: char) -> bool {
    let other = matches!(key, ' ' | '/' | 'g' | 'h' | 'x' | '1'..='9');
    !other && meaning(key).is_none() && paste::printable(key)
}

impl Operate {
    /// Whether this key began a sentence before the engine said if this home has a line for it.
    pub(super) fn began_early(&self, code: KeyCode) -> bool {
        let home = matches!(self.home.page(), HomePage::Home | HomePage::Welcome);
        self.frame.is_none() && home && matches!(code, KeyCode::Char(c) if only_text(c))
    }

    /// Open the line on a home without a goal, and take it away again where it does not belong. A
    /// line with text on it stays.
    pub(super) fn keep_canvas(&mut self, now: Instant) {
        let empty = self.snapshot().is_some_and(|s| s.goals.is_empty());
        if self.frame.is_some() && !empty {
            self.canvas_closed = false;
        }
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        let fits = empty && writable;
        if self.compose.is_some() {
            if !fits && !self.busy() && self.canvas_blank() {
                self.close_compose(now);
            }
            return;
        }
        let home = matches!(self.home.page(), HomePage::Home | HomePage::Welcome);
        let over = self.goal_page || !self.over.is_empty() || self.palette.is_some();
        let asks = self.asking() || self.dialog.is_some() || self.leaving.is_some();
        if !fits || !home || over || asks || self.canvas_closed || self.busy() {
            return;
        }
        // The beginning of this text is gone, so its rest is no sentence.
        if self.ahead.as_ref().is_some_and(|a| a.goes_on(now)) {
            return;
        }
        let told = self.notice.take();
        // From here on every key belongs to the line.
        self.ahead = None;
        self.open_compose(now);
        if let Some(compose) = &mut self.compose {
            compose.line.unasked = true;
        } else {
            // It cannot open here, so it is not tried again and again.
            self.canvas_closed = true;
        }
        self.notice = told;
    }

    /// Whether the line that opened by itself is still empty. Then this is the home, for a key
    /// that also works there.
    pub(super) fn canvas_blank(&self) -> bool {
        self.compose.as_ref().is_some_and(|c| c.line.unasked) && self.line_is("")
    }

    fn line_is(&self, text: &str) -> bool {
        let draft = self.draft.borrow();
        draft.as_ref().is_some_and(|d| d.editor.text() == text)
    }

    /// Whether the line holds a quick start and nothing of the person's.
    pub(super) fn only_started(&self) -> bool {
        let start = self.compose.as_ref().and_then(|c| c.line.start);
        start.is_some_and(|n| self.line_is(&fill(self.locale(), n)))
    }

    /// Put a quick start on the line. Nothing is sent.
    fn put_start(&mut self, n: usize, now: Instant) {
        let text = fill(self.locale(), n);
        if let (Some(compose), Some(draft)) = (&mut self.compose, self.draft.get_mut()) {
            compose.line.start = Some(n);
            draft.editor.clear();
            draft.editor.insert(&text);
        }
        self.notice = None;
        self.repaint(now);
    }

    /// The key that the only letter on the line can be. Whatever the person does next ends it.
    pub(super) fn take_alone(&mut self) -> Option<char> {
        let (key, _) = self.compose.as_mut()?.line.alone.take()?;
        Some(key)
    }

    /// A key on the line, before it is taken as text. `Some` if that is all it does, with
    /// whether the screen closes.
    pub(super) fn canvas_key(
        &mut self,
        key: KeyEvent,
        alone: Option<char>,
        now: Instant,
    ) -> Option<bool> {
        self.compose.as_ref()?;
        if self.sent.is_some() || !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        let pressed = key.kind == KeyEventKind::Press && key.modifiers.is_empty();
        // Until this key the letter could be one of the home, and then no suggestion is shown.
        if pressed && alone.is_none() && self.take_suggestion(key.code) {
            return Some(false);
        }
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => Some(self.run_alone(alone?, now)),
            KeyCode::Tab => {
                let start = self.compose.as_ref().and_then(|c| c.line.start);
                if self.only_started() {
                    self.put_start(start.map_or(0, |n| (n + 1) % STARTS.len()), now);
                } else if self.line_is("") {
                    self.put_start(0, now);
                }
                Some(false)
            }
            KeyCode::BackTab => {
                self.switch_mode(now);
                Some(false)
            }
            KeyCode::Char(c) if self.canvas_blank() => {
                let key = dubeolsik(c).unwrap_or(c);
                let line = &mut self.compose.as_mut()?.line;
                if key == '/' {
                    // It leads to the line on every home.
                    line.unasked = false;
                    self.notice = None;
                    return Some(false);
                }
                line.alone = meaning(key).map(|_| (key, now));
                None
            }
            _ => None,
        }
    }

    /// Run the key that the only letter on the line was. True closes the screen.
    fn run_alone(&mut self, key: char, now: Instant) -> bool {
        if let Some(n) = start(key) {
            self.put_start(n, now);
            return false;
        }
        if key == 'p' {
            if let Some(draft) = self.draft.get_mut() {
                draft.editor.clear();
            }
            let step = self.snapshot().map(running::pause);
            if let Some(step) = step {
                self.run_step(step, now);
            }
            return false;
        }
        self.close_compose(now);
        self.key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE), now)
    }

    /// The letter that nothing followed.
    pub(super) fn follow_alone(&mut self, now: Instant) {
        let line = self.compose.as_mut().map(|c| &mut c.line);
        let due = |(key, at): &mut (char, Instant)| {
            !needs_enter(*key) && now.saturating_duration_since(*at) >= ALONE
        };
        if let Some((key, _)) = line.and_then(|line| line.alone.take_if(due)) {
            self.closed |= self.run_alone(key, now);
        }
    }

    fn alone_hint(&self, l: Locale) -> Option<(String, Color)> {
        let (key, _) = self.compose.as_ref()?.line.alone?;
        let text = if needs_enter(key) {
            T::LoneKeyEnter
        } else {
            T::LoneKey
        };
        let does = meaning(key)?.text(l);
        let text = text.fill(l, &[("key", &key.to_string()), ("does", does)]);
        Some((text, GOLD))
    }

    /// Draw it if all of it fits. If not, the page of a new goal has the same line and scrolls.
    pub(super) fn draw_canvas(&self, r: Rect, b: &mut Buffer) -> bool {
        let l = self.locale();
        let (Some(compose), Some(s)) = (&self.compose, self.snapshot()) else {
            return false;
        };
        if compose.choosing || !self.refusals.is_empty() || !s.goals.is_empty() {
            return false;
        }
        background(r, b);
        let a = r.width.saturating_sub(2).min(96);
        let a = area(r, (r.width - a) / 2, 0, a, r.height);
        let facts = Facts::new(s);
        let sheet = self.compose_sheet(l, compose);
        let folder = sheet.lines;
        let folder_rows = count(&folder, a.width) as u16;
        let status = self.status(l).or_else(|| self.alone_hint(l));
        let status_rows = status
            .as_ref()
            .map_or(1, |(text, _)| Self::status_height(text, a.width, 4));
        let foot = self.foot(l, T::KeysGoal, r, b);
        let mut told: Vec<(String, Color)> = self.above(l, a.width).into_iter().collect();
        if let Some(first) = decide_order(s).first() {
            let n = s.todo.decide_now.len().to_string();
            let values = [("n", &*n), ("title", &notice(l, &first.title))];
            told.push((T::CanvasWaits.fill(l, &values), GOLD));
        } else if !s.todo.fyi.is_empty() {
            let n = s.todo.fyi.len().to_string();
            told.push((T::CanvasNotes.fill(l, &[("n", &n)]), MUTED));
        }
        // The bar, the badges, one line of greeting, the input in its frame and the quick starts.
        let least = 2 + told.len() as u16 + 1 + 3 + 1 + folder_rows + status_rows + foot;
        let Some(mut free) = r.height.checked_sub(least) else {
            return false;
        };
        let mut take = |rows: u16| {
            let fits = free >= rows;
            free -= if fits { rows } else { 0 };
            fits
        };
        let title = take(1);
        let input = if take(2) { 5 } else { 3 };
        let nuri = self.home.prefs.character && take(5);
        let makeup = take(1);
        let gaps = [take(1), take(1), take(1)].map(u16::from);

        bar(b, r, 0, brand());
        let at = brand().width() as u16 + 2;
        let logins = self.home.logins.map_or_else(Line::default, |logins| {
            let (text, color) = facts::logged_in(l, logins);
            Line::from(span(format!(" ● {text} "), color))
        });
        let room = area(r, at, 0, r.width - at - logins.width() as u16, 1);
        let fits = Line::from(sheet.head.as_str()).width() <= usize::from(room.width);
        let head = if fits {
            &sheet.head
        } else {
            mode_name(l, compose.mode)
        };
        clipped(b, room, 0, head, WHITE);
        row(b, r, 0, logins.right_aligned());
        row(b, a, 1, facts.badges(l, a.width, None));
        let mut y = 2;
        if makeup {
            clipped(b, a, y, &facts.makeup(a.width), MUTED);
            y += 1;
        }
        for (text, color) in &told {
            clipped(b, a, y, text, *color);
            y += 1;
        }
        // What is left over goes above and below.
        y += gaps[0] + free / 3;
        let (hello, ask) = (T::CanvasHello.text(l), T::CanvasAsk.text(l));
        if nuri {
            Nuri {
                mood: self.home.mood(),
                tick: self.home.frame(),
            }
            .render(area(a, 0, y, 12, 6), b);
            clipped(b, area(a, 14, y + 2, a.width, 1), 0, hello, WHITE);
            clipped(b, area(a, 14, y + 3, a.width, 1), 0, ask, TEXT);
            y += 6;
        } else {
            let both = format!("{hello} {ask}");
            let fits = Line::from(both.as_str()).width() <= usize::from(a.width);
            let text = if fits && self.home.prefs.character {
                &both
            } else {
                ask
            };
            clipped(b, a, y, text, WHITE);
            y += 1;
        }
        y += gaps[1];
        let line_area = area(a, 0, y, a.width, input);
        self.draw_draft(l, line_area, b);
        let started = self.only_started();
        let empty = self.line_is("");
        if empty {
            let inner = area(line_area, 2, 1, a.width.saturating_sub(4), 1);
            clipped(b, inner, 0, T::CanvasExample.text(l), MUTED);
        }
        y += input;
        if empty || started {
            if title {
                clipped(b, a, y, T::CanvasStarts.text(l), MUTED);
            }
            row(b, a, y + u16::from(title), self.starts(l, compose, started));
        } else if let Some(line) = self.suggestion_line(l, Some(a.width)) {
            row(b, a, y, line);
        }
        y += 1 + u16::from(title) + gaps[2];
        Paragraph::new(folder)
            .wrap(Wrap { trim: false })
            .render(area(a, 0, y, a.width, folder_rows), b);
        if let Some((text, color)) = status {
            let y = r.height - foot - status_rows;
            let status = Paragraph::new(span(text, color)).wrap(Wrap { trim: false });
            status.render(spare(area(a, 0, y, a.width, status_rows)), b);
        }
        let room = area(a, 0, 1, a.width, r.height - foot - status_rows - 1);
        self.draw_modal(l, room, room, b);
        self.mouse.borrow_mut().remove_region(Focus::LivePeek);
        self.row_shown.set(true);
        self.painted.set(true);
        true
    }

    fn starts(&self, l: Locale, compose: &Compose, started: bool) -> Line<'static> {
        let mut line = Line::default();
        for (n, (name, _)) in STARTS.iter().enumerate() {
            let chosen = started && compose.line.start == Some(n);
            // Its number is a key only on the line that opened by itself.
            let number = if compose.line.unasked {
                format!("{} ", n + 1)
            } else {
                String::new()
            };
            let gap = if n > 0 { "   " } else { "" };
            let text = format!("{gap}{number}{}", name.text(l));
            line.push_span(span(text, if chosen { GOLD } else { TEXT }));
        }
        line
    }
}
