//! The mouse on the operating screen (DESIGN.md §26.13, §26.9). It selects and scrolls, and never
//! runs an action. A double click takes the whole text of a page for `Ctrl+C`.
use super::{Link, Notice, Operate, RETRY, T, chip::Folded, mapping::word};
use crate::{
    input::Focus,
    interaction::{
        mouse::Rect as Cells,
        paste,
        terminal::{CopyRoute, select_bypass},
    },
    link::LinkError,
};
use orch_contract::{Scalar, SettingKey, SettingsView};
use ratatui::{
    crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind as K},
    layout::Rect,
};
use serde_json::{Value, json};
use std::{
    sync::mpsc::{Receiver, TryRecvError},
    time::Instant,
};

/// Whether the mouse is on, and who decided it.
#[derive(Default)]
pub(super) enum Choice {
    /// Nobody yet.
    Open,
    /// The answer could not be read. Ask again then.
    Later(Instant),
    Asked(Receiver<Result<Value, LinkError>>),
    #[default]
    Made,
}

pub(super) fn cells(r: Rect) -> Cells {
    Cells {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

impl Operate {
    /// Whether the terminal should report the mouse. The terminal loop follows it.
    pub fn mouse_on(&self) -> bool {
        self.mouse_on
    }

    /// The start of this run with `--mouse` or `--no-mouse`, whatever the setting says.
    pub fn set_mouse(&mut self, on: bool) {
        self.mouse_on = on;
        self.mouse_choice = Choice::Made;
    }

    /// Let the setting `ui.mouse` decide, once the engine has answered.
    pub fn ask_mouse_setting(&mut self) {
        self.mouse_choice = Choice::Open;
    }

    /// The terminal did not switch, so the old mode stays in force.
    pub fn mouse_failed(&mut self) {
        self.mouse_on = !self.mouse_on;
        self.tell(T::MouseFailed);
    }

    /// `Ctrl+T`, for this run only.
    pub(super) fn toggle_mouse(&mut self) {
        self.set_mouse(!self.mouse_on);
        self.mouse.get_mut().clear_selection();
        let (text, detail) = if self.mouse_on {
            let how = word(self.locale(), select_bypass());
            (T::MouseOn, Some(how))
        } else {
            (T::MouseOff, None)
        };
        self.notice = Some(Notice {
            text,
            detail,
            about: None,
        });
    }

    /// Ask the engine for the setting `ui.mouse`, until it has answered once.
    pub(super) fn follow_mouse_setting(&mut self, now: Instant) {
        match &self.mouse_choice {
            Choice::Made => {}
            Choice::Later(at) if now < *at => {}
            Choice::Open | Choice::Later(_) => {
                if let Link::Live(watch) = &self.link
                    && let Ok(answer) = watch.query("settings", json!({}))
                {
                    self.mouse_choice = Choice::Asked(answer);
                }
            }
            Choice::Asked(answer) => {
                let answer = match answer.try_recv() {
                    Err(TryRecvError::Empty) => return,
                    Ok(Ok(value)) => serde_json::from_value::<SettingsView>(value).ok(),
                    _ => None,
                };
                let Some(view) = answer else {
                    self.mouse_choice = Choice::Later(now + RETRY);
                    return;
                };
                let row = view.rows.iter().find(|r| r.key == SettingKey::UiMouse);
                self.mouse_on = row.is_none_or(|r| r.value != Scalar::Bool(false));
                self.mouse_choice = Choice::Made;
            }
        }
    }

    pub(super) fn pointer(&mut self, event: MouseEvent, now: Instant) {
        let left = K::Down(MouseButton::Left);
        if !self.mouse_on || !event.modifiers.is_empty() {
            return;
        }
        let up = event.kind == K::ScrollUp;
        let wheel = up || event.kind == K::ScrollDown;
        let step = if up { KeyCode::Up } else { KeyCode::Down };
        if let Some(palette) = &mut self.palette {
            if wheel {
                palette.navigate(step);
            }
            return;
        }
        if self.asking() || self.dialog.is_some() || self.leaving.is_some() {
            return;
        }
        if wheel {
            if self.draft.get_mut().is_some() || self.finding() {
                // The arrows belong to the input, the wheel to the page above it.
                let follows = self.follow.get() && !self.finding();
                self.follow.set(follows);
                let at = self.scroll.get();
                self.scroll.set(if up {
                    at.saturating_sub(1)
                } else {
                    at.saturating_add(1)
                });
            } else {
                let _ = self.key(step.into(), now);
            }
            return;
        }
        if !self.goal_page && self.compose.is_none() && self.over.is_empty() {
            if event.kind == left {
                self.home.click(event.column, event.row);
            }
            return;
        }
        // Parts of a page wrap by words, so only an input can be selected cell by cell.
        let mouse = self.mouse.get_mut();
        if matches!(event.kind, K::Drag(_)) && self.pressed != Some(Focus::Input) {
            return;
        }
        let hit = mouse.handle(event, now);
        if event.kind != left {
            return;
        }
        self.pressed = hit.map(|(focus, _)| focus);
        if let Some((Focus::Input, at)) = hit {
            let locale = self.locale();
            if let Some(draft) = self.draft.get_mut() {
                let at = Folded::new(locale, &draft.editor).source(at);
                draft.editor.set_cursor(at);
            }
        }
    }

    /// Whether the text of the page waits for `Ctrl+C`.
    pub(super) fn page_selected(&self) -> bool {
        let picked = self.mouse.borrow().selection();
        picked.is_some_and(|(pane, _)| pane == Focus::LivePeek)
    }

    pub(super) fn drop_page_selection(&mut self) {
        if self.page_selected() {
            self.mouse.get_mut().clear_selection();
        }
    }

    /// `Ctrl+C` on a selection. False without one.
    pub(super) fn copy_selection(&mut self) -> bool {
        if !self.painted.get() {
            // The page that was selected is not on the screen now.
            self.drop_page_selection();
        }
        let locale = self.locale();
        let mouse = self.mouse.get_mut();
        let picked = match (mouse.selection(), self.draft.get_mut()) {
            // The input draws a long paste as a label, and the person wants the text behind it.
            (Some((Focus::Input, shown)), Some(draft)) => {
                let behind = Folded::new(locale, &draft.editor).behind(shown);
                draft.editor.text().get(behind)
            }
            // All of the page is marked, with what came in since.
            (Some((Focus::LivePeek, _)), _) => mouse.text(Focus::LivePeek),
            _ => mouse.selected(),
        };
        let Some(text) = picked.map(paste::plain) else {
            return false;
        };
        let copied = (self.copier)(&text) != CopyRoute::Manual;
        let n = text.chars().count().to_string();
        let detail = T::CopiedChars.fill(locale, &[("n", &n)]);
        self.notice = Some(if copied {
            Notice {
                text: T::Copied,
                detail: Some(detail),
                about: None,
            }
        } else {
            Notice {
                text: T::CopySelected,
                detail: None,
                about: None,
            }
        });
        true
    }
}
