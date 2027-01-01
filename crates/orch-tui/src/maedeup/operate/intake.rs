//! Screen 0's entry, and the choice of a playbook (DESIGN.md §25.1, §25.2).
//!
//! Nothing is sent while a goal is written. The folder is looked up for the person to see, and
//! the link checks it again when the goal starts.
use super::{
    Draft, Operate, P, Purpose, T,
    attach::{self, Attached},
    canvas,
    draw::labelled,
    find,
    page::{Found, Look, Request},
    running,
    suggest::Suggest,
};
use crate::{interaction::editor::Editor, maedeup::mapping::plain};
use orch_client::intent::{self, Intent};
use orch_contract::{
    ApprovalMode, EngineState, FolderInfo, FolderKind, GoalPhase, GoalRow, Phase0Session,
    PlaybookKind, TodoKind,
};
use ratatui::crossterm::event::KeyCode;
use serde_json::json;
use std::{path::Path, time::Instant};

/// The numbers of the list, in the contract's order.
pub(super) const PLAYBOOKS: [(PlaybookKind, T); 5] = [
    (PlaybookKind::Feature, T::Feature),
    (PlaybookKind::Prototype, T::Prototype),
    (PlaybookKind::Bugfix, T::Bugfix),
    (PlaybookKind::Hillclimb, T::Hillclimb),
    (PlaybookKind::Gardening, T::Gardening),
];

pub(super) struct Compose {
    pub line: canvas::Typing,
    /// The finished goal that this one goes on from (§25.6). Esc leads back to its page.
    pub from: Option<String>,
    /// The engine has opened the draft that goes on from it.
    pub drafted: Option<String>,
    /// The sentence that goes out once it has.
    start: Option<Request>,
    /// Where this terminal is, or the folder of a draft. The engine can run somewhere else.
    path: String,
    /// The sentence is written, and this folder needs a choice before anything is made in it.
    pub choosing: bool,
    /// Always sent, so that the goal runs the way the screen says.
    pub mode: ApprovalMode,
    /// The files the sentence names, as they were read.
    pub files: Vec<Attached>,
    pub suggest: Suggest,
    /// The goal whose page was open last.
    open: Option<String>,
}

impl Compose {
    /// What goes out first for this start. The engine opens a draft that goes on from the
    /// finished goal, and the sentence then fills it. Without a sentence nothing is opened.
    pub fn first(&mut self, start: Request) -> Request {
        let from = self.from.clone().filter(|_| self.drafted.is_none());
        let Some(goal_id) = from.filter(|_| matches!(start.params, P::Phase0Start { .. })) else {
            return start;
        };
        self.start = Some(start);
        Request::about(&goal_id.clone(), P::GoalFollowup { goal_id })
    }

    pub fn look(&self) -> Look {
        Look::Query("folder", json!({ "path": self.path }))
    }
}

/// A goal that a follow-up opened, and whose sentence nobody has written yet (§25.6).
pub(super) fn draft(s: &Phase0Session) -> bool {
    s.phase == GoalPhase::Intake && s.input_text.text.trim().is_empty()
}

impl Operate {
    /// Write a new goal for the folder this terminal is in.
    pub(super) fn open_compose(&mut self, now: Instant) {
        let here = std::env::current_dir().ok();
        match here.and_then(|p| p.into_os_string().into_string().ok()) {
            Some(path) => self.compose_in(path, now),
            None => self.tell(T::FolderRefused),
        }
    }

    /// Write the goal of a draft. The engine fills that draft when a goal of its folder starts.
    pub(super) fn open_draft(&mut self, goal: &str, now: Instant) {
        let s = self.snapshot().and_then(|s| find(s, goal));
        let Some(shown) = s.filter(|s| draft(s)).map(|s| &s.folder.path_display) else {
            return;
        };
        let home = std::env::var("HOME").ok();
        let path = match (shown.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => format!("{home}/{rest}"),
            _ => shown.clone(),
        };
        self.compose_in(path, now);
        if let Some(compose) = &mut self.compose {
            compose.drafted = Some(goal.to_owned());
        }
    }

    fn compose_in(&mut self, path: String, now: Instant) {
        if self.busy() {
            return;
        }
        match self.frame.as_ref().map(|f| f.writable()) {
            Some(true) => {}
            Some(false) => return self.tell(T::NoRights),
            None => return self.tell(self.away),
        }
        let mode = self
            .snapshot()
            .map_or(ApprovalMode::ReviewImportant, |s| s.modes.approval_default);
        let open = self.goal.take();
        self.fetch = None;
        self.result = None;
        self.refusals.clear();
        self.notice = None;
        self.scroll.set(0);
        self.compose = Some(Compose {
            line: canvas::Typing::default(),
            from: None,
            drafted: None,
            start: None,
            path,
            choosing: false,
            mode,
            files: Vec::new(),
            suggest: Suggest::default(),
            open,
        });
        self.draft.replace(Some(Draft {
            goal: String::new(),
            purpose: Purpose::Goal,
            editor: Editor::default(),
        }));
        self.repaint(now);
    }

    pub(super) fn close_compose(&mut self, now: Instant) {
        if let Some(compose) = self.compose.take() {
            self.goal = compose.open;
        }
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

    /// The sentence changed. The disk is read only when it names other files than before.
    pub(super) fn find_files(&mut self, again: bool) -> bool {
        let (Some(compose), Some(draft)) = (&mut self.compose, self.draft.get_mut()) else {
            return false;
        };
        let text = draft.editor.text();
        let paths = attach::named(text, Path::new(&compose.path));
        if !again && attach::same_files(&compose.files, &paths) {
            return false;
        }
        let files = attach::load(text.trim(), paths);
        let changed = files != compose.files;
        compose.files = files;
        changed
    }

    pub(super) fn switch_mode(&mut self, now: Instant) {
        if let Some(compose) = &mut self.compose {
            compose.mode = match compose.mode {
                ApprovalMode::Auto => ApprovalMode::ReviewImportant,
                _ => ApprovalMode::Auto,
            };
            self.notice = None;
            self.repaint(now);
        }
    }

    /// Enter on the written sentence.
    pub(super) fn start_goal(&mut self, now: Instant) {
        if self.only_started() {
            return self.tell(T::FillFirst);
        }
        // Only what the screen listed goes out.
        if self.find_files(true) {
            self.repaint(now);
            return self.tell(T::FilesChanged);
        }
        let draft = self.draft.get_mut().as_ref();
        if let Some(intent) = draft.and_then(|d| intent::read(d.editor.text())) {
            return self.propose(intent, now);
        }
        if draft.is_some_and(|d| !attach::sentence_fits(d.editor.text())) {
            return self.tell(T::TooLong);
        }
        let unclear = draft.is_some_and(|d| intent::mentions(d.editor.text()));
        if !self.ask_whose(unclear, now) {
            self.start_new(unclear, now);
        }
    }

    /// While a goal is at work the sentence can be feedback for it (§25.5), so the person says
    /// which it is. A line that was opened for a certain goal is about that one.
    fn ask_whose(&mut self, unclear: bool, now: Instant) -> bool {
        let text = match self.draft.get_mut() {
            Some(draft) => draft.editor.text().trim().to_owned(),
            None => return false,
        };
        let (Some(s), Some(compose)) = (self.snapshot(), &self.compose) else {
            return false;
        };
        if compose.from.is_some() || compose.drafted.is_some() {
            return false;
        }
        let l = s.modes.locale;
        let running = s.goals.iter().filter(|g| g.phase == GoalPhase::Running);
        let mut goals: Vec<_> = running.collect();
        let named = intent::goal(&text);
        // The one that the sentence names, then the one that was open last.
        goals.sort_by_key(|g| {
            let id = Some(&g.goal_id);
            (id != named.as_ref(), id != compose.open.as_ref())
        });
        if goals.is_empty() {
            return false;
        }
        let feedback = |g: &&GoalRow| {
            let (id, title) = (plain(&g.goal_id), labelled(l, &g.title));
            let answer = T::AsFeedback.fill(l, &[("goal", &id), ("title", &title)]);
            let params = P::FeedbackSubmit {
                goal_id: g.goal_id.clone(),
                text: text.clone(),
            };
            let request = Request::about(&g.goal_id, params);
            (answer, Some(request))
        };
        let mut answers: Vec<_> = goals.iter().map(feedback).collect();
        answers.push((T::AsNewGoal.text(l).to_owned(), None));
        let notes = [
            (unclear, T::NoAction),
            (!compose.files.is_empty(), T::FilesStay),
        ];
        let notes = notes.iter().filter(|(on, _)| *on).map(|(_, t)| t.text(l));
        let detail = notes.collect::<Vec<_>>().join(" ");
        let detail = Some(detail).filter(|d| !d.is_empty());
        self.ask_among(T::AskWhose, detail, answers, now);
        true
    }

    /// Start the sentence as a new goal in this folder. `unclear` asks first.
    pub(super) fn start_new(&mut self, unclear: bool, now: Instant) {
        match self.folder().map(|f| f.kind) {
            // What may have been meant as an action starts nothing by itself (§18.1).
            Some(FolderKind::Empty | FolderKind::Git) if unclear => {
                if let Some(request) = self.goal_request("here") {
                    self.ask_first(T::AskNewGoal, None, request, now);
                }
            }
            Some(FolderKind::Empty | FolderKind::Git) => self.send_goal("here", now),
            Some(FolderKind::Plain) => {
                if let Some(compose) = &mut self.compose {
                    compose.choosing = true;
                }
                self.notice = None;
                self.repaint(now);
            }
            Some(FolderKind::Refused) => self.tell(T::FolderRefused),
            _ => {
                // `r` is a letter here, so Enter looks again.
                if let Some(fetch) = &mut self.fetch {
                    fetch.again = true;
                }
                self.tell(T::Loading);
            }
        }
    }

    /// The sentence names something orch already does (§18.1). It is shown first, like every
    /// other action, and a hold is lifted on its own row, where its choices are.
    fn propose(&mut self, intent: Intent, now: Instant) {
        let params = match intent {
            Intent::Act(params) => params,
            Intent::Release(id) => {
                let row = self.snapshot().and_then(|s| {
                    let row = intent::held(s, &id)?;
                    let target = row.target.as_ref()?;
                    let card = s.cards.iter().find(|c| c.card_id == target.id)?;
                    Some((card.goal_id.clone(), row.item_id.clone()))
                });
                let Some((goal, row)) = row else {
                    return self.tell(T::NotHeld);
                };
                self.compose = None;
                self.draft.replace(None);
                self.show(goal, now);
                return self.keep_row(Some(row), now);
            }
        };
        if matches!(params, P::Resume { target: None, .. })
            && let Some(s) = self.snapshot()
        {
            let of = |kinds: &[TodoKind]| {
                let mut rows = s.todo.decide_now.iter();
                rows.find(|row| kinds.contains(&row.kind))
            };
            if let Some(row) = of(&[TodoKind::ResumeAll, TodoKind::ResumePause]) {
                let request = *running::on_row(row, params);
                return self.ask_first(T::AskResumeAll, None, request, now);
            }
            // The question says what changed, and the request names the row that said so.
            let mut rows = s.todo.decide_now.iter();
            if let Some(row) = rows.find(|row| row.repo_changes.is_some())
                && let Some(repo) = &row.target
            {
                let mut why = running::changed(s.modes.locale, row);
                why.extend(row.detail.as_ref().map(|d| d.text.clone()));
                let params = P::Resume {
                    scope: "repo".into(),
                    target: Some(repo.id.clone()),
                };
                let request = *running::on_row(row, params);
                return self.ask_first(T::AskResumeRepo, Some(why.join(" · ")), request, now);
            }
            if s.engine.state == EngineState::Running {
                let part = of(&[TodoKind::ResumeScope]).is_some();
                return self.tell(if part {
                    T::StoppedInPart
                } else {
                    T::NothingStopped
                });
            }
        }
        let title = match &params {
            P::Stop { target: None, .. } => T::AskStopAll,
            P::Stop { .. } => T::AskStop,
            P::Pause { .. } => T::AskPause,
            P::Resume { target: None, .. } => T::AskResumeAll,
            _ => T::AskResume,
        };
        let detail = match &params {
            P::Stop { target: None, .. } => self.snapshot().map(|s| {
                let label = T::AskRunning.text(s.modes.locale);
                format!("{label} {}", s.counters.running)
            }),
            P::Stop { target, .. } | P::Resume { target, .. } => target.clone(),
            _ => None,
        };
        let request = Request {
            target: None,
            ..Request::about("", params)
        };
        self.ask_first(title, detail, request, now);
    }

    pub(super) fn choose_folder(&mut self, code: KeyCode, now: Instant) {
        let choice = match code {
            KeyCode::Char('1') => Some("git_init"),
            KeyCode::Char('2') => Some("subdir"),
            KeyCode::Char('3') => None,
            KeyCode::Esc if self.sent.is_none() => {
                if let Some(compose) = &mut self.compose {
                    compose.choosing = false;
                }
                return self.repaint(now);
            }
            _ => return,
        };
        self.press(code, 0, now);
        if !self.ready(now) {
            return;
        }
        if let Some(choice) = choice {
            self.send_goal(choice, now);
        } else {
            self.close_compose(now);
            self.tell(T::Cancelled);
        }
    }

    fn send_goal(&mut self, folder_choice: &str, now: Instant) {
        if let Some(request) = self.goal_request(folder_choice) {
            self.submit_request(request, true, now);
        }
    }

    fn goal_request(&mut self, folder_choice: &str) -> Option<Request> {
        let draft = self.draft.get_mut().as_ref()?;
        let compose = self.compose.as_ref()?;
        let params = P::Phase0Start {
            text: draft.editor.text().trim().to_owned(),
            attachments: compose.files.iter().filter_map(Attached::input).collect(),
            folder_choice: folder_choice.into(),
            approval_mode: Some(compose.mode),
        };
        // The engine serves one repository. It names the goal in its answer.
        Some(Request {
            target: None,
            ..Request::about("", params)
        })
    }

    /// The answer to the draft that a sentence waits for. True if the sentence went out after it.
    pub(super) fn fill_draft(&mut self, opened: Option<String>, now: Instant) -> bool {
        let Some(compose) = &mut self.compose else {
            return false;
        };
        let (Some(start), Some(draft)) = (compose.start.take(), opened) else {
            return false;
        };
        compose.drafted = Some(draft);
        self.submit_request(start, true, now);
        true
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
            self.send(P::BlueprintSetPlaybook { playbook }, displayed, false, now);
            self.repaint(now);
        }
    }
}
