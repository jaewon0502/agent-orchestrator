//! Leaving while work is under way (DESIGN.md §26.7). Only a choice that the person made is sent,
//! and the screen closes once the engine took it.
use super::{Answer, Link, Operate, T, request_id};
use crate::{
    link::{ExitChoice, Left, left},
    maedeup::theme::*,
};
use orch_contract::{ActionStatus, Locale};
use ratatui::{crossterm::event::KeyCode, text::Line};
use std::{
    sync::mpsc::TryRecvError,
    time::{Duration, Instant},
};

/// How long a first `Ctrl+C` counts.
const TWICE: Duration = Duration::from_secs(2);

/// The open question, with the choice that waits for the engine's answer.
#[derive(Default)]
pub(super) struct Leaving(Option<(ExitChoice, Answer)>);

impl Leaving {
    pub fn waits(&self) -> bool {
        self.0.is_some()
    }

    pub fn lines(&self, l: Locale) -> Vec<Line<'static>> {
        let chosen = self.0.as_ref().map(|(choice, _)| *choice);
        let mut lines = vec![Line::from(span(T::ExitTitle.text(l), WHITE))];
        for (choice, text) in [
            (ExitChoice::Background, T::ExitBackground),
            (ExitChoice::Pause, T::ExitPause),
            (ExitChoice::StopAll, T::ExitStop),
        ] {
            let color = if chosen == Some(choice) { GOLD } else { TEXT };
            lines.push(Line::from(span(text.text(l), color)));
        }
        lines
    }
}

impl Operate {
    /// How the person left, once the engine took the choice. The terminal loop ends on it, and
    /// nobody has to ask again.
    pub fn left(&self) -> Option<ExitChoice> {
        self.left
    }

    /// `q`: ask first if work is under way. True closes the screen. Whoever cannot send a choice
    /// from here leaves as well, and the terminal that holds the lease asks (§22.3).
    pub(super) fn quit(&mut self, now: Instant) -> bool {
        let latest = match &self.link {
            Link::Live(watch) => watch.latest_frame().ok(),
            _ => None,
        };
        let asks = latest.is_some_and(|f| f.writable() && left(&f.snapshot) != Left::Nothing);
        if asks {
            self.leaving = Some(Leaving::default());
            self.notice = None;
            self.repaint(now);
        }
        !asks
    }

    /// `Ctrl+C` and `Ctrl+Q` do the first that fits: empty the input, close what is open over the
    /// page, then leave. `Ctrl+C` leaves only when pressed twice, and it never stops any work.
    pub(super) fn interrupt(&mut self, ctrl_c: bool, now: Instant) -> bool {
        let first = self.interrupted.take();
        if ctrl_c && self.copy_selection() {
            return false;
        }
        let over = self.asking() || self.dialog.is_some() || self.leaving.is_some();
        if !over && let Some(palette) = &self.palette {
            let typed = ctrl_c && !palette.query().text().is_empty();
            self.palette = None;
            if typed {
                self.open_palette(now);
            }
            return false;
        }
        if !over
            && !self.canvas_blank()
            && let Some(draft) = self.draft.get_mut()
        {
            if ctrl_c && self.sent.is_none() && !draft.editor.text().is_empty() {
                draft.editor.clear();
                self.find_files(false);
                self.repaint(now);
            } else {
                self.back(now);
            }
            return false;
        }
        if over {
            self.back(now);
            return false;
        }
        if self.picking {
            self.picking = false;
            self.repaint(now);
            return false;
        }
        if self.rules.take().is_some() {
            self.repaint(now);
            return false;
        }
        if self.started.is_some() {
            self.close_compose(now);
            return false;
        }
        if ctrl_c && !first.is_some_and(|at| now.saturating_duration_since(at) <= TWICE) {
            self.interrupted = Some(now);
            self.tell(T::ExitHint);
            return false;
        }
        self.quit(now)
    }

    /// The hint goes when a second press would no longer count.
    pub(super) fn forget_interrupt(&mut self, now: Instant) {
        let late = |at: &mut Instant| now.saturating_duration_since(*at) > TWICE;
        if self.interrupted.take_if(late).is_some() {
            self.notice.take_if(|n| n.text == T::ExitHint);
        }
    }

    /// A key while the question is open.
    pub(super) fn choose_exit(&mut self, code: KeyCode, now: Instant) {
        let choice = match code {
            KeyCode::Esc => return self.back(now),
            KeyCode::Char('1') => ExitChoice::Background,
            KeyCode::Char('2') => ExitChoice::Pause,
            KeyCode::Char('3') => ExitChoice::StopAll,
            _ => return,
        };
        let Some(leaving) = self.leaving.as_mut().filter(|l| !l.waits()) else {
            return;
        };
        if self.cut.get() {
            return self.tell(T::Widen);
        }
        if !self.painted.get() {
            return;
        }
        let sent = match &self.link {
            Link::Live(watch) => watch.exit_choice(request_id(), choice).ok(),
            _ => None,
        };
        match sent {
            Some(answer) => {
                leaving.0 = Some((choice, answer));
                self.notice = None;
            }
            None => self.tell(self.away),
        }
    }

    /// The engine's answer to the choice. Nothing is sent again without the person.
    pub(super) fn receive_exit(&mut self) {
        let Some(leaving) = &mut self.leaving else {
            return;
        };
        let Some((choice, answer)) = &leaving.0 else {
            return;
        };
        let taken = match answer.try_recv() {
            Err(TryRecvError::Empty) => return,
            // The engine takes a full stop before it has carried it out.
            Ok(Ok(r)) if *choice == ExitChoice::StopAll => {
                matches!(r.status, ActionStatus::Done | ActionStatus::Accepted)
            }
            Ok(Ok(r)) => r.status == ActionStatus::Done,
            _ => false,
        };
        if taken {
            self.left = Some(*choice);
        } else {
            leaving.0 = None;
            self.tell(T::ExitUnclear);
        }
    }
}
