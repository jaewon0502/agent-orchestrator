//! `Ctrl+P`: find a command by its Korean or English name (DESIGN.md §26.8, §26.13). A result
//! runs the same key as on the home. The typed words are never run themselves.
use super::{Draft, HomePage, Operate, T, over, running};
use crate::{
    interaction::{Command, MISSING_PAGES, Palette, paste},
    maedeup::theme::*,
};
use orch_contract::Locale;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Position, Rect},
    text::Line,
};
use std::time::Instant;

pub(super) fn name(command: Command) -> T {
    match command {
        Command::StopMenu => T::CmdStop,
        Command::PauseResume => T::CmdPause,
        Command::Goals => T::CmdGoals,
        Command::Orchestration => T::CmdMakeup,
        Command::Settings => T::CmdSettings,
        Command::Briefings => T::CmdSummaries,
        Command::UndoMerge => T::CmdUndo,
        Command::Quit => T::CmdQuit,
        Command::Help => T::CmdHelp,
        Command::Input => T::CmdInput,
        Command::ToggleMouse => T::CmdMouse,
        Command::RawLog => T::CmdLog,
        Command::Events => T::CmdEvents,
        // It has no page yet, so the list never holds it.
        Command::Messages => T::Unsupported,
    }
}

impl Operate {
    pub(super) fn open_palette(&mut self, now: Instant) {
        if self.canvas_blank() {
            self.close_compose(now);
        }
        // An empty line waits below the search, and is there again after its Esc.
        let sent = self.sent.is_some();
        let keeps = |d: &Draft| sent || !d.editor.text().is_empty();
        if self.draft.get_mut().as_ref().is_some_and(keeps) {
            return self.tell(T::PaletteBusy);
        }
        // The log belongs to the attempt that is being watched.
        let watching = |o: &over::Over| matches!(o.page, over::Page::Peek(..));
        let watching = self.over.last().is_some_and(watching);
        let hidden = if watching {
            &MISSING_PAGES[..1]
        } else {
            &MISSING_PAGES[..]
        };
        self.palette = Some(Palette::without(hidden));
        self.notice = None;
    }

    pub(super) fn paste_in_palette(&mut self, text: &str) {
        if let Some(palette) = &mut self.palette {
            palette.paste(&paste::plain(text).replace(['\n', '\t'], " "));
        }
    }

    /// True closes the screen.
    pub(super) fn palette_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let Some(palette) = &mut self.palette else {
            return false;
        };
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        match key.code {
            KeyCode::Esc => self.palette = None,
            KeyCode::Enter if plain => {
                let command = palette.selected();
                if let Some(command) = command {
                    self.palette = None;
                    if self.draft.get_mut().is_some() {
                        self.back(now);
                    }
                    return self.run_command(command, now);
                }
            }
            KeyCode::Char(c) if plain && paste::printable(c) => {
                palette.paste(c.encode_utf8(&mut [0; 4]));
            }
            code if plain => palette.navigate(code),
            code => palette.chord(code, key.modifiers.contains(KeyModifiers::CONTROL)),
        }
        false
    }

    fn run_command(&mut self, command: Command, now: Instant) -> bool {
        match command {
            Command::ToggleMouse => {
                self.toggle_mouse();
                return false;
            }
            Command::Quit => return self.quit(now),
            Command::RawLog => {}
            // It is about the whole queue, so it needs no other page.
            Command::PauseResume => {
                match self.snapshot().map(running::pause) {
                    Some(step) => self.run_step(step, now),
                    None => self.tell(self.away),
                }
                // The Enter that chose it can still be held down.
                self.repaint(now);
                return false;
            }
            _ => {
                self.close_all_over();
                if self.goal_page {
                    self.leave_page(now);
                }
                // Settings, help and a review go back to the home with Esc.
                while !matches!(self.home.page(), HomePage::Home | HomePage::Welcome) {
                    let before = self.home.page();
                    let _ = self.home.key(KeyCode::Esc.into());
                    if self.home.page() == before {
                        break;
                    }
                }
            }
        }
        let key = KeyEvent::new(KeyCode::Char(command.key()), KeyModifiers::NONE);
        self.key(key, now)
    }

    pub(super) fn draw_palette(&self, l: Locale, r: Rect, b: &mut Buffer) {
        let Some(palette) = &self.palette else { return };
        let results: Vec<Command> = palette.results().collect();
        let height = (results.len().max(1) as u16 + 4).min(r.height);
        let a = area(r, 0, 0, r.width, height);
        background(a, b);
        let inner = panel(b, a, format!(" {} ", T::Palette.text(l)), GOLD);
        let query = palette.query();
        let (before, after) = query.text().split_at(query.cursor());
        // The beginning of a long search gives way to where the person writes.
        let room = usize::from(inner.width.saturating_sub(3));
        let mut ends = before.char_indices().map(|(at, _)| &before[at..]);
        let seen = ends.find(|rest| Line::from(*rest).width() <= room);
        let before = seen.unwrap_or_default();
        line(b, inner, 0, format!("> {before}{after}"), WHITE);
        let at = Line::from(before).width() as u16 + 2;
        let at = Position::new(inner.x + at, inner.y);
        if inner.contains(at) {
            self.cursor.set(Some(at));
        }
        let room = inner.height.saturating_sub(2);
        let first = (palette.index() + 1).saturating_sub(room.into());
        if results.is_empty() {
            line(b, inner, 1, T::PaletteNone.text(l), MUTED);
        }
        let rows = results.iter().enumerate().skip(first).take(room.into());
        for (y, (i, command)) in rows.enumerate() {
            let picked = i == palette.index();
            let key = match command {
                Command::ToggleMouse => "Ctrl+T".into(),
                _ => command.key().to_string(),
            };
            let text = format!(
                "{} {}  {key}",
                if picked { "▸" } else { " " },
                name(*command).text(l)
            );
            let color = if picked { WHITE } else { TEXT };
            line(b, inner, y as u16 + 1, text, color);
        }
        if inner.height > 1 {
            clipped(b, inner, inner.height - 1, T::KeysPalette.text(l), GOLD);
        }
    }
}
