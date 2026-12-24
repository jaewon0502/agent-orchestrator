//! What the person does outside the screen: change something in their own editor (DESIGN.md
//! §25.2, §25.5), or log in to a CLI and type a hidden value (§26.13).
//!
//! The screen does not own the terminal. Its owner calls [`Operate::take_edit`] after each turn,
//! lends the terminal to the program and gives the outcome to [`Operate::edited`].
use super::{Notice, Operate, P, Phase, Purpose, T, cards::About};
use crate::{
    interaction::external,
    maedeup::{mapping::plain, terminal::AtKeyboard},
};
use orch_contract::{ActionResult, BlueprintRef};
use std::{collections::HashMap, io, mem, path::PathBuf, process::Command, time::Instant};

pub enum Job {
    /// Files by name. The first ones are read back and the rest are for reference.
    Files(Vec<(String, String)>),
    /// A folder that the engine made. The person says on the page when it is done.
    Folder(PathBuf),
    /// A command that the engine gave out. `back` is what the person reads below it when it
    /// fails, before the screen covers what it said.
    Command { argv: Vec<String>, back: String },
}

impl Job {
    /// Run the program and wait for it. The terminal has to be suspended.
    pub fn run(&self, at_keyboard: Option<AtKeyboard>) -> io::Result<Option<Vec<String>>> {
        match self {
            Self::Files(files) => {
                let files = files.iter().map(|(name, text)| (&**name, &**text));
                external::edit_files(&files.collect::<Vec<_>>())
            }
            Self::Folder(path) => Ok(external::open(path)?.then(Vec::new)),
            Self::Command { argv, back } => {
                let (program, args) = argv.split_first().ok_or(io::ErrorKind::InvalidInput)?;
                let run = at_keyboard.unwrap_or(|command| command.status());
                let done = run(Command::new(program).args(args))?.success();
                if !done {
                    println!("{back}");
                    io::stdin().read_line(&mut String::new())?;
                }
                Ok(done.then(Vec::new))
            }
        }
    }
}

/// The two files that the person writes a design in.
#[derive(Clone, PartialEq)]
struct Text {
    toml: String,
    markdown: String,
}

/// The design of one goal as the person left it, until the engine takes it.
struct Design {
    base: BlueprintRef,
    text: Text,
    /// The person changed it.
    written: bool,
    /// What the person wrote on versions that others replaced meanwhile, by their number.
    earlier: Vec<(i64, Text)>,
}

impl Design {
    /// Whether something that the person wrote is only here.
    fn waits(&self) -> bool {
        self.written || !self.earlier.is_empty()
    }
}

#[derive(Default)]
pub(super) struct Hand {
    /// By goal.
    designs: HashMap<String, Design>,
    /// The goal whose design was opened last.
    goal: String,
    /// The editor is still to open it.
    due: bool,
    /// It is on its way to the engine.
    sent: bool,
    /// The version to open once the engine has stopped its countdown.
    after_hold: Option<BlueprintRef>,
    /// The goal whose plan the person changes once the engine has stopped its countdown, and
    /// whether in the editor or in the input line.
    plan_after_hold: Option<(String, bool)>,
    folder: Option<PathBuf>,
    command: Option<Vec<String>>,
    /// The command has the terminal.
    away: bool,
}

impl Hand {
    /// Whether the person's text about this design waits to be opened again.
    pub fn keeps(&self, goal_id: &str) -> bool {
        self.designs.get(goal_id).is_some_and(Design::waits)
    }

    /// The last request has its answer.
    pub fn answered(&mut self, taken: bool) {
        if mem::take(&mut self.sent) && taken {
            self.designs.remove(&self.goal);
        }
    }

    /// The person no longer waits for the countdown to stop.
    pub fn stay(&mut self) {
        self.after_hold = None;
        self.plan_after_hold = None;
    }
}

/// How a request names `base`: the empty form is no design that could change.
fn named(base: BlueprintRef) -> Option<BlueprintRef> {
    Some(base).filter(|b| b.version > 0)
}

impl Operate {
    /// Ask for the design in its strict form, or go on with what the person wrote on it.
    pub(super) fn open_design(&mut self, now: Instant) {
        let Some(base) = self.changeable().filter(|_| self.ready(now)) else {
            return;
        };
        if self.counting().is_some() {
            // Auto would approve the design while the person writes on it.
            let goal_id = base.goal_id.clone();
            self.send(P::BlueprintHold { goal_id }, None, false, now);
            self.hand.after_hold = self.sent.is_some().then_some(base);
        } else {
            self.give_out(base, now);
        }
    }

    /// Write what the plan should do otherwise, or its cards themselves in the editor.
    pub(super) fn revise_plan(&mut self, in_editor: bool, now: Instant) {
        if self.launch_counts() == Some(false) {
            match self.goal.clone().filter(|_| in_editor) {
                Some(goal) if self.ready(now) => self.ask_cards(About::Plan(goal)),
                Some(_) => {}
                None => self.write(Purpose::Plan, now),
            }
            return;
        }
        // The cards would start while the person writes, and the text could not go out any more.
        if self.ready(now) && self.launch_counts() == Some(true) {
            self.send(P::LaunchHold {}, None, false, now);
            let goal = self.goal.clone().filter(|_| self.sent.is_some());
            self.hand.plan_after_hold = goal.map(|goal| (goal, in_editor));
        }
        if !in_editor {
            self.expect_text(now);
        }
    }

    /// Whether the plan on the page starts by itself.
    fn launch_counts(&self) -> Option<bool> {
        let session = self.session().filter(|s| s.phase == Phase::Launching)?;
        Some(session.countdown_deadline.is_some())
    }

    /// Open the design or the input line that waited for its countdown to stop. A countdown that
    /// still runs, or another page, leaves it closed.
    pub(super) fn open_held(&mut self, now: Instant) {
        if self.busy() {
            return;
        }
        if let Some((goal, in_editor)) = self.hand.plan_after_hold.take() {
            let here = self.goal_page && self.over.is_empty() && self.goal.as_ref() == Some(&goal);
            if here && self.launch_counts() == Some(false) {
                if in_editor {
                    self.ask_cards(About::Plan(goal));
                } else {
                    self.open_line(goal, Purpose::Plan);
                }
            }
            return;
        }
        let Some(base) = self.hand.after_hold.take() else {
            return;
        };
        let here = self.goal_page && self.over.is_empty() && self.counting().is_none();
        match self.changeable().filter(|_| here) {
            Some(shown) if shown == base => self.give_out(base, now),
            Some(_) => self.tell(T::Changed),
            None => {}
        }
    }

    /// The version on the page, while the person can still change it. A design that could not be
    /// made is an empty form, version 0.
    fn changeable(&self) -> Option<BlueprintRef> {
        let session = self.session().filter(|s| s.phase == Phase::Blueprint)?;
        match &session.blueprint {
            Some(bp) => self.displayed().filter(|_| bp.confirmed.is_none()),
            None => self.design_failed(session).then(|| BlueprintRef {
                goal_id: session.goal_id.clone(),
                version: 0,
                hash: String::new(),
            }),
        }
    }

    fn give_out(&mut self, base: BlueprintRef, now: Instant) {
        let kept = self.hand.designs.get(&base.goal_id);
        if kept.is_some_and(|d| d.base == base && d.waits()) {
            (self.hand.goal, self.hand.due) = (base.goal_id, true);
        } else {
            self.send(P::BlueprintExport {}, named(base), false, now);
        }
    }

    /// Open what the engine gave out for the editor, unless the person has left its page.
    pub(super) fn open_result(&mut self) {
        let version = match &self.result {
            Some(ActionResult::BlueprintExport { version, .. }) => *version,
            Some(ActionResult::WorkspacePath { path, .. }) => {
                self.hand.folder = Some(path.into());
                return;
            }
            Some(ActionResult::SuspendCommand { argv, .. }) => {
                self.hand.command = Some(argv.clone());
                self.result = None;
                self.notice = None;
                return;
            }
            _ => return,
        };
        let shown = self.changeable().filter(|b| b.version == version);
        let (Some(ActionResult::BlueprintExport { toml, markdown, .. }), Some(base), true) =
            (self.result.take(), shown, self.goal_page)
        else {
            return self.tell(T::Changed);
        };
        let text = Text { toml, markdown };
        let mut earlier = Vec::new();
        if let Some(old) = self.hand.designs.remove(&base.goal_id) {
            earlier = old.earlier;
            if old.written && old.text != text {
                earlier.push((old.base.version, old.text));
            }
        }
        (self.hand.goal, self.hand.due) = (base.goal_id.clone(), true);
        let design = Design {
            base,
            text,
            written: false,
            earlier,
        };
        self.hand.designs.insert(self.hand.goal.clone(), design);
        self.notice = None;
    }

    /// Something for the person's terminal. Give what came of it to [`Self::edited`].
    pub fn take_edit(&mut self) -> Option<Job> {
        if let Some(argv) = self.hand.command.take() {
            self.hand.away = true;
            let back = T::ConnectBack.text(self.locale()).into();
            return Some(Job::Command { argv, back });
        }
        if let Some(folder) = self.hand.folder.take() {
            if folder.is_dir() {
                return Some(Job::Folder(folder));
            }
            // The engine can be on another computer.
            self.notice = Some(Notice {
                text: T::FolderElsewhere,
                detail: Some(plain(&folder.to_string_lossy())),
                about: None,
            });
            return None;
        }
        if let Some(files) = self.cards.take() {
            return Some(Job::Files(files));
        }
        if !mem::take(&mut self.hand.due) {
            return None;
        }
        let design = self.hand.designs.get(&self.hand.goal)?;
        let files = |name: &str, text: &Text| {
            [
                (format!("{name}.toml"), text.toml.clone()),
                (format!("{name}.md"), text.markdown.clone()),
            ]
        };
        let mut all = Vec::from(files("design", &design.text));
        for (version, text) in &design.earlier {
            all.extend(files(&format!("my-design-v{version}"), text));
        }
        Some(Job::Files(all))
    }

    /// `saved` is `None` if the editor said that it failed: nothing is sent then.
    pub fn edited(&mut self, saved: io::Result<Option<Vec<String>>>, now: Instant) {
        if mem::take(&mut self.hand.away) {
            // What the engine makes of it comes with the feed, but not to a page over the home.
            if let Some(fetch) = &mut self.fetch {
                fetch.again = true;
            }
            return self.tell(match saved {
                Ok(Some(_)) => T::Connected,
                _ => T::ConnectFailed,
            });
        }
        if self.cards.back() {
            return self.cards_edited(saved, now);
        }
        let mut files = match saved {
            Ok(Some(files)) if files.is_empty() => return self.tell(T::FolderClosed),
            Ok(Some(files)) => files.into_iter(),
            Ok(None) => return self.tell(T::Cancelled),
            Err(_) => return self.tell(T::EditorFailed),
        };
        let mut saved = || {
            let (toml, markdown) = (files.next()?, files.next()?);
            Some(Text { toml, markdown })
        };
        let (Some(text), Some(design)) = (saved(), self.hand.designs.get_mut(&self.hand.goal))
        else {
            return;
        };
        for (_, old) in &mut design.earlier {
            // The person can go on writing in these too.
            if let Some(text) = saved() {
                *old = text;
            }
        }
        if text != design.text {
            design.text = text.clone();
            design.written = true;
        } else if !design.written {
            return self.tell(T::NothingEdited);
        }
        if text.toml.trim().is_empty() {
            return self.tell(T::Empty);
        }
        let base = design.base.clone();
        // Looking takes in the newest frame, so the version is compared after it.
        let ready = self.ready(now);
        if self.frame.is_some() {
            match self.changeable() {
                None => {
                    let making = self
                        .session()
                        .is_some_and(|s| s.phase == Phase::Blueprint && s.blueprint.is_none());
                    return self.tell(if making {
                        T::DesignMaking
                    } else {
                        T::DesignLeft
                    });
                }
                Some(shown) if shown != base => return self.tell(T::DesignMoved),
                Some(_) => {}
            }
        }
        if !ready {
            return;
        }
        let params = P::BlueprintReplace {
            base_version: base.version,
            toml: text.toml,
            markdown: text.markdown,
        };
        self.send(params, named(base), false, now);
        self.hand.sent = self.sent.is_some();
    }
}
