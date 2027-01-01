//! Terminal events in, local state and at most one typed intent out (§26.7–13).
//! Only the screen knows which contract row or challenge it actually displayed.
pub mod editor;
pub(crate) mod external;
pub mod mouse;
pub(crate) mod option;
mod palette;
pub mod paste;
pub mod terminal;

pub use crate::input::Focus;
use crate::{
    input::{HomeInput, KeyAction},
    link::{Completions, EngineLink, InputFrame},
    state::ScreenState,
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use editor::{Editor, MAX_BYTES, Viewport};
use mouse::{Mouse, Rect};
use orch_client::EngineClient;
use orch_contract::{ActionSpec, TerminalInfo, TodoItem};
pub use palette::{Command, Palette};
pub(crate) use palette::{MISSING_PAGES, shortcut};
use std::{
    io,
    time::{Duration, Instant},
};
use terminal::Terminal;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modal {
    Commands,
    Quit,
    Dialog,
    Confirmation,
}

/// Text stays in the draft/selection, never in a logged event or command name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Intent {
    None,
    Resize(u16, u16),
    Click(Focus, usize),
    Navigate(Focus, KeyCode),
    Activate(Focus),
    Select(u8),
    RowKey(char),
    Command(Command),
    DialogKey(Modal, KeyCode),
    Closed(Modal),
    StopAll,
    Submit,
    EditPaste,
    PasteEdited,
    EditorCancelled,
    EditorFailed,
    TooLarge,
    Redacted,
    Unavailable,
    CopySelection,
    CopyResult(terminal::CopyRoute),
    MouseChanged(bool),
    ExitHint,
}

/// Bind to exactly one structured action on the currently selected row.
/// Reserved home keys (notably arena 'p') are never active on the row.
pub fn row_action(row: &TodoItem, key: KeyCode) -> Option<&ActionSpec> {
    let name = match key {
        KeyCode::Enter => "enter".to_owned(),
        KeyCode::Char(c)
            if c.is_ascii_lowercase()
                && c != 'i'
                && (c == 'r' || palette::shortcut(c).is_none()) =>
        {
            c.to_string()
        }
        _ => return None,
    };
    let mut actions = row.actions.iter().filter(|a| a.key == name);
    let action = actions.next()?;
    actions.next().is_none().then_some(action)
}

enum InputSource<'a> {
    Link {
        frame: InputFrame,
        state: Option<&'a ScreenState>,
        list: Option<&'a Completions>,
    },
    Frame(&'a InputFrame),
}

/// A visible, current suggestion supplied by the screen, never a query on each keystroke.
pub struct Context<'a> {
    source: InputSource<'a>,
    terminal: Option<&'a TerminalInfo>,
    visible: Option<usize>,
}

impl<'a> Context<'a> {
    pub fn new<C: EngineClient>(link: &'a EngineLink<C>) -> Self {
        Self {
            source: InputSource::Link {
                frame: link.input_frame(None),
                state: link.input_state(),
                list: None,
            },
            terminal: None,
            visible: None,
        }
    }

    fn frame(&self) -> &InputFrame {
        match &self.source {
            InputSource::Link { frame, .. } => frame,
            InputSource::Frame(frame) => frame,
        }
    }

    pub fn writable(&self) -> bool {
        self.frame().writable()
    }

    pub fn can_stop(&self) -> bool {
        self.frame().can_stop()
    }

    fn completion(&self) -> Option<(&'a Completions, usize)> {
        let choices = match self.source {
            InputSource::Link { list, .. } => list,
            InputSource::Frame(frame) => frame.choices(),
        };
        choices.zip(self.visible)
    }

    /// Use the same frame and index as the rendered ghost. No engine borrow
    /// or synchronous query is needed on the foreground event loop.
    ///
    /// ```
    /// use crossterm::event::{Event, KeyCode};
    /// use orch_mock::MockEngine;
    /// use orch_tui::interaction::{Context, Intent, Interaction};
    /// use orch_tui::link::EngineLink;
    /// use std::time::Instant;
    ///
    /// let mut link = EngineLink::new(MockEngine::load("autocomplete_ghost").unwrap());
    /// link.connect().unwrap();
    /// let mut ui = Interaction::default();
    /// let frame = link.input_frame(None);
    /// for c in ['ㅑ', 'C'] {
    ///     let event = Event::Key(KeyCode::Char(c).into());
    ///     assert_eq!(ui.handle(event, Instant::now(), Context::from_frame(&frame, None), true), Intent::None);
    /// }
    /// // Send the eligible prefix to the engine task. Publish the matching reply
    /// // with its snapshot only if the request ID is still current.
    /// let prefix = ui.completion_prefix().unwrap();
    /// let reply = link.autocomplete(&prefix).unwrap();
    /// let frame = link.input_frame(Some(&reply));
    /// let visible = frame.candidates(&prefix).first().map(|_| 0);
    /// let context = Context::from_frame(&frame, visible);
    /// let tab = Event::Key(KeyCode::Tab.into());
    /// assert_eq!(ui.handle(tab, Instant::now(), context, true), Intent::None);
    /// assert_eq!(ui.draft().text(), "C00013 보류 해제");
    /// ```
    pub fn from_frame(frame: &'a InputFrame, visible: Option<usize>) -> Self {
        Self {
            source: InputSource::Frame(frame),
            terminal: None,
            visible,
        }
    }

    /// Without a capability report, explicit copies leave the selection for manual copying.
    pub fn with_terminal(mut self, terminal: &'a TerminalInfo) -> Self {
        self.terminal = Some(terminal);
        self
    }

    /// For direct EngineLink callers. A retired subscription cannot supply a choice.
    pub fn with_completion(mut self, list: &'a Completions, index: usize) -> Self {
        if let InputSource::Link {
            state, list: slot, ..
        } = &mut self.source
        {
            *slot = list.on(*state).then_some(list);
            self.visible = Some(index);
        } else {
            self.visible = None;
        }
        self
    }
}

#[derive(Default)]
pub struct Interaction {
    home: HomeInput,
    draft: Editor,
    page: usize,
    editor_scrolled: bool,
    editor_hidden: bool,
    pub mouse: Mouse,
    modal: Option<Modal>,
    confirming: bool,
    palette: Palette,
    last_interrupt: Option<Instant>,
    last_enter: Option<Instant>,
    guard_submit: bool,
    guard_palette_enter: bool,
    // Some(true) means the submitted draft has not been edited since dispatch.
    submitted: Option<bool>,
}

impl Interaction {
    pub fn focus(&self) -> Focus {
        self.home.focus()
    }
    pub fn modal(&self) -> Option<Modal> {
        self.modal
    }
    pub fn draft(&self) -> &Editor {
        &self.draft
    }

    /// Use NFC for the autocomplete query only. Never send a chip, a multiline
    /// draft or a recognized credential to the suggestion provider.
    pub fn completion_prefix(&self) -> Option<String> {
        let text = self.draft.text();
        if self.focus() != Focus::Input
            || self.modal.is_some()
            || self.draft.cursor() != text.len()
            || !self.draft.chips().is_empty()
        {
            return None;
        }
        completion_query(text)
    }

    pub fn palette(&self) -> Option<&Palette> {
        (self.modal == Some(Modal::Commands)).then_some(&self.palette)
    }
    pub fn take_alias_hint(&mut self) -> bool {
        self.home.take_alias_hint()
    }

    /// Use the same viewport for rendering and hit testing. Re-register on resize.
    pub fn set_editor(&mut self, area: Rect) -> Viewport {
        self.page = area.height.into();
        let mut view = self.draft.viewport(area.width.into(), self.page);
        if let Some((top, left)) = self.mouse.editor_gesture_view() {
            // A press on a different line can snap left to a new wide glyph.
            // Keep using the cells the user pressed until the gesture ends.
            view.top = top;
            view.left = left;
        } else if self.editor_scrolled {
            view.top = self.mouse.offset(Focus::Input);
        }
        self.mouse
            .set_editor(area, self.draft.text(), view.top, view.left);
        view.top = self.mouse.offset(Focus::Input);
        view
    }

    pub fn open(&mut self, modal: Modal) {
        self.mouse.clear_selection();
        self.last_interrupt = None;
        self.modal = Some(modal);
        self.confirming = false;
        self.palette = Palette::default();
    }

    pub fn close(&mut self) -> Intent {
        self.palette = Palette::default();
        self.modal.take().map_or(Intent::None, Intent::Closed)
    }

    /// A delayed reply must not discard newer edits. A rejected draft needs another Enter.
    pub fn finish_submission(&mut self, accepted: bool) {
        if self.submitted.take() == Some(true) && accepted {
            self.draft.clear();
            self.edited();
        }
    }

    fn edited(&mut self) {
        self.guard_submit = false;
        self.guard_palette_enter = false;
        self.editor_scrolled = false;
        self.mouse.remove_region(Focus::Input);
        self.mouse.clear_selection();
        if let Some(same) = &mut self.submitted {
            *same = false;
        }
    }

    /// Terminal owns the real capture setting. A failed write leaves the old mode in force.
    pub fn handle_terminal(
        &mut self,
        event: Event,
        now: Instant,
        context: Context<'_>,
        terminal: &mut Terminal,
    ) -> io::Result<Intent> {
        let clipboard = context.terminal.map(|t| t.clipboard.as_str());
        match self.handle(event, now, context, terminal.mouse()) {
            Intent::Command(Command::ToggleMouse) => {
                terminal.set_mouse(!terminal.mouse())?;
                Ok(Intent::MouseChanged(terminal.mouse()))
            }
            Intent::CopySelection => {
                let route = match (clipboard, self.mouse.selected()) {
                    (Some(kind @ ("osc52" | "native")), Some(text)) => {
                        terminal::copy(text, kind == "osc52")
                    }
                    _ => terminal::CopyRoute::Manual,
                };
                Ok(Intent::CopyResult(route))
            }
            Intent::EditPaste => self.edit_paste(terminal, external::edit),
            intent => Ok(intent),
        }
    }

    fn edit_paste(
        &mut self,
        terminal: &mut Terminal,
        edit: impl FnOnce(&str) -> io::Result<Option<String>>,
    ) -> io::Result<Intent> {
        let Some(range) = self.draft.current_paste() else {
            return Ok(Intent::None);
        };
        // Commit a successful save before resuming raw mode. If the terminal
        // cannot be restored, the event loop still owns the edited draft.
        terminal.safe_suspend(|| {
            let saved = match edit(&self.draft.text()[range.clone()]) {
                Ok(Some(text)) => text,
                Ok(None) => return Ok(Intent::EditorCancelled),
                Err(e) if e.kind() == io::ErrorKind::FileTooLarge => return Ok(Intent::TooLarge),
                Err(_) => return Ok(Intent::EditorFailed),
            };
            let Ok((changed, masked)) = self.draft.edit_paste(range, &saved) else {
                return Ok(Intent::TooLarge);
            };
            if changed {
                self.edited();
            }
            Ok(if masked {
                Intent::Redacted
            } else if changed {
                Intent::PasteEdited
            } else {
                Intent::None
            })
        })
    }

    pub fn handle(
        &mut self,
        event: Event,
        now: Instant,
        context: Context<'_>,
        capture: bool,
    ) -> Intent {
        match event {
            Event::Resize(w, h) => {
                self.editor_hidden = w < 32 || h < 10;
                self.mouse.resize(w, h);
                Intent::Resize(w, h)
            }
            Event::FocusLost => {
                self.mouse.cancel_gesture();
                self.last_interrupt = None;
                Intent::None
            }
            Event::Mouse(event) if capture && self.modal.is_none() => {
                let top = self.mouse.offset(Focus::Input);
                if let Some((focus, byte)) = self.mouse.handle(event, now) {
                    self.home.focus_on(focus);
                    if focus == Focus::Input {
                        self.draft.set_cursor(byte);
                    }
                    return Intent::Click(focus, byte);
                }
                if top != self.mouse.offset(Focus::Input) {
                    self.editor_scrolled = true;
                }
                Intent::None
            }
            Event::Paste(text) => {
                self.last_interrupt = None;
                self.paste(&text)
            }
            Event::Key(key) => self.key(key, now, context),
            _ => Intent::None,
        }
    }

    fn paste(&mut self, text: &str) -> Intent {
        let search = self.modal == Some(Modal::Commands);
        if !search && (self.modal.is_some() || self.home.focus() != Focus::Input) {
            return Intent::None;
        }
        if text.len() > MAX_BYTES {
            return Intent::TooLarge;
        }
        let clean = paste::plain(text);
        if clean.is_empty() {
            return Intent::None;
        }
        let clean = if search {
            clean.replace(['\n', '\t'], " ")
        } else {
            clean
        };
        let active = if search {
            &mut self.palette.query
        } else {
            &mut self.draft
        };
        let Ok(masked) = active.insert_paste(&clean, !search) else {
            return Intent::TooLarge;
        };
        if search {
            self.palette.index = 0;
        } else {
            self.edited();
        }
        if masked {
            Intent::Redacted
        } else {
            Intent::None
        }
    }

    fn interrupt(&mut self, now: Instant) -> Intent {
        if self.mouse.selected().is_some() {
            return Intent::CopySelection;
        }
        if self.modal == Some(Modal::Commands) && !self.palette.query.text().is_empty() {
            self.palette = Palette::default();
        } else if self.modal.is_some() {
            return self.close();
        } else if !self.draft.text().is_empty() {
            // Clear a visible draft before arming exit (§26.7), even after Esc or Tab.
            if !self.editor_hidden {
                self.draft.clear();
                self.edited();
            }
        } else if self
            .last_interrupt
            .replace(now)
            .and_then(|t| now.checked_duration_since(t))
            .is_some_and(|d| d <= Duration::from_secs(2))
        {
            self.open(Modal::Quit);
        } else {
            return Intent::ExitHint;
        }
        Intent::None
    }

    fn command(&mut self, command: Command) -> Intent {
        match command {
            Command::Quit => self.open(Modal::Quit),
            Command::Input => self.home.focus_on(Focus::Input),
            Command::ToggleMouse => {
                self.mouse.cancel_for_capture();
                return Intent::Command(command);
            }
            _ => return Intent::Command(command),
        }
        Intent::None
    }

    fn key(&mut self, key: KeyEvent, now: Instant, context: Context<'_>) -> Intent {
        use KeyCode::*;
        use KeyModifiers as M;
        let KeyEvent {
            code,
            modifiers,
            kind,
            ..
        } = key;
        if kind == KeyEventKind::Release {
            if code == Enter {
                self.last_enter = None;
            }
            return Intent::None;
        }
        if kind == KeyEventKind::Press && code != Enter {
            self.guard_submit = false;
            self.guard_palette_enter = false;
        }
        // Legacy terminals report a held Enter as a stream of presses. Never
        // let a short burst accept a new challenge, skip a redaction review,
        // submit a covered draft or activate the destination of a palette command.
        if code == Enter && modifiers.is_empty() {
            let previous = self.last_enter.replace(now);
            let guarded = self.modal == Some(Modal::Confirmation)
                || self.guard_palette_enter
                || (self.guard_submit && self.modal.is_none() && self.focus() == Focus::Input);
            if guarded
                && previous
                    .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(750))
            {
                return Intent::None;
            }
            self.guard_submit = self.modal.is_some();
            self.guard_palette_enter = false;
        }
        let typing = self.modal == Some(Modal::Commands)
            || (self.modal.is_none() && self.home.focus() == Focus::Input);
        // Normalize BS before filtering repeats so holding it works like DEL.
        let (code, modifiers) = if typing && modifiers == M::CONTROL && code == Char('h') {
            (Backspace, M::NONE)
        } else {
            (code, modifiers)
        };
        let movement = matches!(
            code,
            Up | Down | Left | Right | Home | End | PageUp | PageDown
        );
        if kind == KeyEventKind::Repeat
            && !(movement
                || (typing
                    && matches!(code, Backspace | Delete | Char(_))
                    && code != Char('!')
                    && (modifiers - M::SHIFT).is_empty()))
        {
            return Intent::None;
        }
        if modifiers == M::CONTROL && code == Char('c') {
            return self.interrupt(now);
        }
        self.last_interrupt = None;
        if modifiers == M::CONTROL {
            return match code {
                Char('t') => self.command(Command::ToggleMouse),
                Char('p') if self.modal.is_none() => {
                    self.open(Modal::Commands);
                    Intent::None
                }
                Char('p') if self.modal == Some(Modal::Commands) => self.close(),
                Char('q') if self.modal.is_some() => self.close(),
                Char('q') => self.command(Command::Quit),
                Char('e') if typing && self.modal.is_none() && !self.draft.chips().is_empty() => {
                    Intent::EditPaste
                }
                Char('j') if typing && self.modal.is_none() => self.insert("\n"),
                _ => Intent::None,
            };
        }
        if typing && code == Char('!') && modifiers - M::SHIFT == M::ALT {
            return if self.modal.is_some() {
                self.search_key(code)
            } else {
                self.insert("!")
            };
        }
        if !(modifiers - M::SHIFT).is_empty() {
            return Intent::None;
        }
        if let Char(c) = code
            && (self.modal.is_none() || c == '!')
        {
            return match self.home.character(c) {
                KeyAction::StopAll if !context.can_stop() => Intent::Unavailable,
                KeyAction::StopAll => {
                    if self.modal == Some(Modal::Confirmation) {
                        self.modal = None;
                    }
                    Intent::StopAll
                }
                KeyAction::Insert(c) => self.insert(c.encode_utf8(&mut [0; 4])),
                KeyAction::Shortcut(n @ '1'..='9') => Intent::Select(n as u8 - b'0'),
                KeyAction::Shortcut(key) => self.shortcut(key),
                KeyAction::Focus(_) | KeyAction::Ignore => Intent::None,
            };
        }
        if code == Esc {
            if self.mouse.clear_selection() {
                return Intent::None;
            }
            if self.modal.is_some() {
                return self.close();
            }
            if self.home.leave_input() {
                return Intent::None;
            }
            return Intent::Navigate(self.home.focus(), Esc);
        }
        let code = if code == Tab && modifiers == M::SHIFT {
            BackTab
        } else {
            code
        };
        if let Some(modal) = self.modal {
            if modifiers == M::SHIFT && code == Enter {
                return Intent::None;
            }
            if modal == Modal::Commands {
                return self.search_key(code);
            }
            if code == Enter && !context.writable() && modal != Modal::Quit {
                return Intent::Unavailable;
            }
            if modal == Modal::Confirmation {
                if code != Enter || self.confirming {
                    return Intent::None;
                }
                self.confirming = true;
                return Intent::DialogKey(modal, Enter);
            }
            return match code {
                Tab | BackTab | Enter | Char('1'..='9') | Up | Down | Left | Right | Home | End
                | PageUp | PageDown => Intent::DialogKey(modal, code),
                _ => Intent::None,
            };
        }
        if typing
            && kind == KeyEventKind::Press
            && matches!(code, Tab | Right)
            && context.writable()
            && let Some((list, index)) = context.completion()
            && let Some(prefix) = self.completion_prefix()
            && let Some(suffix) = list.suffix(&prefix, index)
        {
            return self.insert(suffix);
        }
        if matches!(code, Tab | BackTab) {
            self.home.cycle(code == BackTab);
            return Intent::None;
        }
        if typing {
            return match code {
                Enter if modifiers == M::SHIFT => self.insert("\n"),
                Enter => self.submit(context.writable()),
                _ => {
                    let before = self.draft.text().len();
                    if self.draft.key(code, self.page) {
                        self.editor_scrolled = false;
                        if self.draft.text().len() != before {
                            self.edited();
                        } else {
                            self.mouse.clear_selection();
                        }
                    }
                    Intent::None
                }
            };
        }
        match code {
            Enter if !context.writable() && self.home.focus() == Focus::Todo => Intent::Unavailable,
            Enter if modifiers.is_empty() => Intent::Activate(self.home.focus()),
            k if movement => {
                self.mouse.scroll_key(self.home.focus(), k);
                Intent::Navigate(self.home.focus(), k)
            }
            _ => Intent::None,
        }
    }

    fn search_key(&mut self, code: KeyCode) -> Intent {
        match code {
            KeyCode::Enter => {
                let selected = self.palette.results().nth(self.palette.index);
                if let Some(command) = selected {
                    self.guard_palette_enter = true;
                    let _ = self.close();
                    return self.command(command);
                }
            }
            KeyCode::Char(c) if paste::printable(c) => {
                self.palette.index = 0;
                if !self.palette.query.insert(c.encode_utf8(&mut [0; 4])) {
                    return Intent::TooLarge;
                }
            }
            _ => self.palette.navigate(code),
        }
        Intent::None
    }

    fn insert(&mut self, text: &str) -> Intent {
        if !self.draft.insert(text) {
            return Intent::TooLarge;
        }
        self.edited();
        Intent::None
    }

    fn submit(&mut self, writable: bool) -> Intent {
        if !writable {
            return Intent::Unavailable;
        }
        if self.submitted.is_some() || self.draft.text().trim().is_empty() {
            return Intent::None;
        }
        match self.draft.mask_before_submit() {
            Ok(true) => {
                self.edited();
                self.guard_submit = true;
                return Intent::Redacted;
            }
            Err(()) => return Intent::TooLarge,
            Ok(false) => {}
        }
        self.submitted = Some(true);
        Intent::Submit
    }

    fn shortcut(&mut self, key: char) -> Intent {
        if let Some(command) = palette::shortcut(key)
            && (command != Command::RawLog || self.home.focus() == Focus::LivePeek)
        {
            return self.command(command);
        }
        if self.home.focus() == Focus::Todo && key.is_ascii_lowercase() {
            Intent::RowKey(key)
        } else {
            Intent::None
        }
    }
}

/// The UI and direct engine-task calls share the same query boundary.
pub(crate) fn completion_query(text: &str) -> Option<String> {
    if text.len() > MAX_BYTES || !text.chars().all(paste::printable) {
        return None;
    }
    let prefix: String = text.nfc().collect();
    (prefix.len() <= MAX_BYTES && !paste::private_prefix(&prefix)).then_some(prefix)
}

/// Compare whole graphemes so completing "모" can never supply the trailing
/// consonant of "목". Keep the draft and the candidate suffix byte-for-byte.
pub(crate) fn completion_suffix<'a>(nfc_prefix: &str, candidate: &'a str) -> Option<&'a str> {
    let count = nfc_prefix.graphemes(true).count();
    let (end, _) = candidate.grapheme_indices(true).nth(count)?;
    candidate[..end]
        .nfc()
        .eq(nfc_prefix.chars())
        .then_some(&candidate[end..])
}

#[cfg(test)]
mod tests {
    use super::completion_suffix;

    #[test]
    fn suggestions_extend_whole_graphemes_only() {
        assert_eq!(completion_suffix("목", "목표 G1"), Some("표 G1"));
        assert_eq!(completion_suffix("모", "목표 G1"), None);
        assert_eq!(completion_suffix("목", "목"), None);
        assert_eq!(completion_suffix("e", "e\u{301}clair"), None);
        assert_eq!(completion_suffix("👩", "👩‍💻 코드"), None);
        assert_eq!(completion_suffix("가", "가나"), Some("나"));
    }
}
