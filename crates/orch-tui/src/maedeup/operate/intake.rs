//! Screen 0's entry, and the choice of a playbook (DESIGN.md §25.1, §25.2).
//!
//! Nothing is sent while a goal is written. The folder is looked up for the person to see, and
//! the link checks it again when the goal starts.
use super::{
    Draft, Operate, P, Purpose, T,
    page::{Found, Look, Request},
};
use crate::interaction::editor::Editor;
use orch_contract::{FolderInfo, FolderKind, PlaybookKind};
use ratatui::crossterm::event::KeyCode;
use serde_json::json;
use std::time::Instant;

/// The numbers of the list, in the contract's order.
pub(super) const PLAYBOOKS: [(PlaybookKind, T); 5] = [
    (PlaybookKind::Feature, T::Feature),
    (PlaybookKind::Prototype, T::Prototype),
    (PlaybookKind::Bugfix, T::Bugfix),
    (PlaybookKind::Hillclimb, T::Hillclimb),
    (PlaybookKind::Gardening, T::Gardening),
];

pub(super) struct Compose {
    /// Where this terminal is. The engine can run somewhere else.
    path: String,
    /// The sentence is written, and this folder needs a choice before anything is made in it.
    pub choosing: bool,
}

impl Compose {
    pub fn look(&self) -> Look {
        Look::Query("folder", json!({ "path": self.path }))
    }
}

impl Operate {
    pub(super) fn open_compose(&mut self, now: Instant) {
        if self.busy() {
            return;
        }
        match self.frame.as_ref().map(|f| f.writable()) {
            Some(true) => {}
            Some(false) => return self.tell(T::NoRights),
            None => return self.tell(T::Offline),
        }
        let here = std::env::current_dir().ok();
        let Some(path) = here.and_then(|p| p.into_os_string().into_string().ok()) else {
            return self.tell(T::FolderRefused);
        };
        self.goal = None;
        self.fetch = None;
        self.result = None;
        self.refusals.clear();
        self.notice = None;
        self.scroll.set(0);
        self.compose = Some(Compose {
            path,
            choosing: false,
        });
        self.draft.replace(Some(Draft {
            goal: String::new(),
            purpose: Purpose::Goal,
            editor: Editor::default(),
        }));
        self.repaint(now);
    }

    pub(super) fn close_compose(&mut self, now: Instant) {
        self.compose = None;
        self.started = None;
        self.draft.replace(None);
        self.fetch = None;
        self.notice = None;
        self.leave_page(now);
    }

    /// `None` while the engine has not described the folder in a form this screen knows.
    pub(super) fn folder(&self) -> Option<FolderInfo> {
        match self.fetch.as_ref()?.answer.as_ref()? {
            Ok(Found::Json(value)) => serde_json::from_value(value.clone()).ok(),
            _ => None,
        }
    }

    /// Enter on the written sentence.
    pub(super) fn start_goal(&mut self, now: Instant) {
        match self.folder().map(|f| f.kind) {
            Some(FolderKind::Empty | FolderKind::Git) => self.send_goal("here"),
            Some(FolderKind::Plain) => {
                if let Some(compose) = &mut self.compose {
                    compose.choosing = true;
                }
                self.notice = None;
                self.repaint(now);
            }
            Some(FolderKind::Refused) => self.tell(T::FolderRefused),
            _ => self.tell(T::LoadFailed),
        }
    }

    pub(super) fn choose_folder(&mut self, code: KeyCode, now: Instant) {
        let choice = match code {
            KeyCode::Char('1') => "git_init",
            KeyCode::Char('2') => "subdir",
            KeyCode::Char('3') if self.sent.is_none() => {
                self.close_compose(now);
                return self.tell(T::Cancelled);
            }
            KeyCode::Esc if self.sent.is_none() => {
                if let Some(compose) = &mut self.compose {
                    compose.choosing = false;
                }
                return self.repaint(now);
            }
            _ => return,
        };
        if self.ready(now) {
            self.send_goal(choice);
        }
    }

    fn send_goal(&mut self, folder_choice: &str) {
        let Some(text) = self
            .draft
            .get_mut()
            .as_ref()
            .map(|d| d.editor.text().trim().to_owned())
        else {
            return;
        };
        let params = P::Phase0Start {
            text,
            attachments: Vec::new(),
            folder_choice: folder_choice.into(),
            approval_mode: None,
        };
        // The engine serves one repository. It names the goal in its answer.
        let request = Request {
            target: None,
            ..Request::about("", params)
        };
        self.submit_request(request, true);
    }

    /// Go on to the questions of the goal that was just started, once the feed has it.
    pub(super) fn show_started(&mut self, now: Instant) {
        let Some(goal) = self.started.clone() else {
            return;
        };
        if self.pages().iter().any(|(id, _)| *id == goal) {
            self.compose = None;
            self.started = None;
            self.draft.replace(None);
            self.show(goal, now);
        }
    }

    pub(super) fn choose_playbook(&mut self, code: KeyCode, now: Instant) {
        let KeyCode::Char(c @ '1'..='5') = code else {
            if code == KeyCode::Esc {
                self.picking = false;
                self.repaint(now);
            }
            return;
        };
        let (playbook, _) = PLAYBOOKS[c as usize - '1' as usize];
        let session = self.session().and_then(|s| s.blueprint.as_ref());
        if session.is_some_and(|b| b.playbook == playbook) {
            return self.tell(T::SamePlaybook);
        }
        let displayed = self.displayed();
        if self.ready(now) {
            self.picking = false;
            self.send(P::BlueprintSetPlaybook { playbook }, displayed, false);
            self.repaint(now);
        }
    }
}
