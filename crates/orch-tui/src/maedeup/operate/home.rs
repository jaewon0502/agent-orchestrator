//! The keys of the home: what the selected row of `todo` offers (DESIGN.md §26.4, §26.11).
use super::{
    Content, NO_ROW, Operate, P, SETTLE, T, events::Part, find, finish, over::Page, page::Step,
    peek, running, stop,
};
use crate::link::ForegroundFrame;
use crate::maedeup::{Page as HomePage, Source, mapping::decide_order};
use orch_contract::{
    EngineState, GoalPhase, GoalRow, Snapshot, TargetRef, TodoItem, TodoKind, Urgency, ids::Kind,
};
use ratatui::crossterm::event::KeyCode;
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Instant};

/// The keys a row may name (§26.11). The other letters belong to the home.
const ROW_KEYS: [&str; 5] = ["enter", "x", "c", "d", "r"];

/// What a key does to the selected row.
enum Act {
    /// Open the goal's page, at this row if the page lists it, and press the key there.
    Page {
        goal: String,
        row: Option<String>,
        press: bool,
    },
    /// Open the diagnosis of this undone card's row on the page of its finished goal.
    Hold {
        goal: String,
        row: String,
    },
    Run(Step),
    Over(Page),
    /// Nothing here can act on it: only its text can be read.
    Read,
}

/// Whether the goal has its finish page. One whose merges were all undone runs again and keeps its
/// old briefing.
fn finished(g: &GoalRow) -> bool {
    use GoalPhase::{Briefing, Done, Landed};
    g.briefing_id.is_some() && matches!(g.phase, Briefing | Landed | Done)
}

/// The finished goal whose last merge `u` offers to undo. Only a briefing names a merge, so while
/// a goal that already merged something goes on, which merge is the last one is not known here.
fn last_undo(s: &Snapshot) -> Result<String, T> {
    let (done, open): (Vec<&GoalRow>, Vec<_>) = s.goals.iter().partition(|g| finished(g));
    if open.iter().any(|g| g.cards_merged > 0) {
        return Err(T::UndoRunning);
    }
    let last = done
        .into_iter()
        .max_by(|a, b| a.updated_at.total_cmp(&b.updated_at));
    last.map(|g| g.goal_id.clone()).ok_or(T::UndoNone)
}

/// The goal that a target belongs to.
pub(super) fn goal_of(s: &Snapshot, target: &TargetRef) -> Option<String> {
    match target.kind {
        Kind::Goal => Some(target.id.clone()),
        Kind::Card => {
            let mut cards = s.cards.iter();
            let card = cards.find(|c| c.card_id == target.id)?;
            Some(card.goal_id.clone())
        }
        Kind::Briefing => {
            let mut goals = s.goals.iter();
            let goal = goals.find(|g| g.briefing_id.as_ref() == Some(&target.id))?;
            Some(goal.goal_id.clone())
        }
        _ => None,
    }
}

/// The page over the home that answers a row without a goal.
fn own_page(row: &TodoItem) -> Option<Page> {
    use TodoKind as K;
    Some(match row.kind {
        K::ControlApply => Page::Control(row.item_id.clone()),
        K::SkillsConfirm => Page::Skills(BTreeSet::new()),
        // The CLIs and the routes are the first part of the settings.
        K::CredentialMissing
        | K::TokenAge
        | K::AgyLogin
        | K::OfferingToken
        | K::NoCrossVerifier
        | K::CliStopped
        | K::CliRefused
        | K::CliFollowed => Page::Settings,
        _ => return None,
    })
}

impl Operate {
    /// Whether the home or a page over it is on the screen, and not the page of a goal.
    pub(super) fn at_home(&self) -> bool {
        self.compose.is_none() && (!self.goal_page || !self.over.is_empty())
    }

    /// What a request from here is about: a goal's page, or the home as `""`.
    pub(super) fn here(&self) -> String {
        if self.at_home() {
            return String::new();
        }
        self.goal.clone().unwrap_or_default()
    }

    /// What a request from the home depends on. Counts and activity change all the time and no
    /// request depends on them.
    pub(super) fn home_content(s: &Snapshot) -> Content {
        let rows = s.todo.decide_now.iter().chain(&s.todo.fyi);
        let rows: Vec<Value> = rows.map(|i| json!([i.item_id, i.version])).collect();
        Content::Home(json!({
            "rows": rows,
            "state": s.engine.state,
            "paused": s.engine.paused_reason,
            "stops": s.engine.stops,
        }))
    }

    /// The row selected on the home, if the newest frame still has it as it was drawn.
    fn home_row(&self) -> Option<&TodoItem> {
        let (id, version) = self.home.selected_row()?;
        let todo = &self.snapshot()?.todo;
        let mut rows = todo.decide_now.iter().chain(&todo.fyi);
        rows.find(|i| i.item_id == *id && i.version == *version)
    }

    /// The page of the row's goal, and the row's name there if it can be selected.
    fn page_of(&self, s: &Snapshot, row: &TodoItem) -> Option<(String, Option<String>)> {
        let goal = match (&row.target, &row.package) {
            (Some(target), None) => goal_of(s, target)?,
            (_, Some(package)) => package.goal_id.clone(),
            (None, None) => return None,
        };
        if find(s, &goal).is_some() {
            return Some((goal, None));
        }
        let (module, view) = self.view(s, &goal)?;
        let named = |i| (module.row_name)(&view, i).as_ref() == Some(&row.item_id);
        let listed = (0..(module.rows)(&view)).any(named);
        Some((goal, listed.then(|| row.item_id.clone())))
    }

    /// What Enter on this row opens. The page of a finished goal has no list with the row of an
    /// undone card in it, so its diagnosis opens at once.
    fn open_of(&self, s: &Snapshot, row: &TodoItem) -> Option<Act> {
        let (goal, listed) = self.page_of(s, row)?;
        let ended = s.goals.iter().any(|g| g.goal_id == goal && finished(g));
        if ended && running::undone_hold(s, &goal, &row.item_id).is_some() {
            let row = row.item_id.clone();
            return Some(Act::Hold { goal, row });
        }
        Some(Act::Page {
            goal,
            row: listed,
            press: false,
        })
    }

    fn act_of(&self, s: &Snapshot, row: &TodoItem, key: &str) -> Option<Act> {
        if key == "enter"
            && let Some(act) = self.open_of(s, row)
        {
            return Some(act);
        }
        let page = self.page_of(s, row);
        if key == "enter"
            && row.kind == TodoKind::BriefingUnread
            && let Some(target) = &row.target
        {
            return Some(Act::Over(Page::Summary(target.id.clone())));
        }
        if key == "enter" && row.kind == TodoKind::ModelPlanChanged {
            return Some(Act::Over(Page::Makeup));
        }
        let step = running::row_step(s, row, key);
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        if key == "enter"
            && !(writable && step.is_some())
            && let Some(page) = own_page(row)
        {
            return Some(Act::Over(page));
        }
        if let Some(step) = step {
            // A note can be read where its key may not be used.
            let reads = !writable && row.urgency == Urgency::Fyi;
            return Some(if reads { Act::Read } else { Act::Run(step) });
        }
        let looks = || {
            let mut specs = row.actions.iter();
            specs.any(|a| a.key == key && a.query.is_some())
        };
        match page {
            Some((goal, Some(row))) if looks() => Some(Act::Page {
                goal,
                row: Some(row),
                press: true,
            }),
            _ => (key == "enter").then_some(Act::Read),
        }
    }

    /// Whether Enter on this row of the home asks the engine to resume. A stop can hold up more
    /// than a running goal, so none has to be there for it (§26.4).
    pub(super) fn resumes(&self, s: &Snapshot, row: &TodoItem) -> bool {
        matches!(self.act_of(s, row, "enter"), Some(Act::Run(Step::Send(request)))
            if matches!(request.params, P::Resume { .. }))
    }

    /// The keys of the home itself (§26.11). No row of `todo` has one of these letters.
    pub(super) fn run_home_key(&mut self, code: KeyCode, now: Instant) -> bool {
        let KeyCode::Char(key @ ('b' | 'e' | 'o' | 'p' | 's' | 'u' | 'w')) = code else {
            return false;
        };
        if key == 'o' && self.frame.is_none() {
            // Without the engine only the settings of this screen are there.
            return false;
        }
        let Some(s) = self.snapshot() else {
            self.tell(self.away);
            return true;
        };
        match key {
            'b' => self.open_over(Page::Summaries, now),
            'e' => self.open_over(Page::Events(Part::default()), now),
            'w' => self.open_over(Page::Makeup, now),
            'o' => self.open_over(Page::Settings, now),
            'p' => {
                let step = running::pause(s);
                self.press(code, self.home.selected, now);
                self.run_step(step, now);
            }
            's' => self.open_stop(now),
            _ => match last_undo(s) {
                Ok(goal) => {
                    self.show(goal, now);
                    self.open.push((finish::UNDO.into(), 0, None));
                }
                Err(why) => self.tell(why),
            },
        }
        true
    }

    /// Open what can be stopped, at the card that the keys were on. Where that card is gone or
    /// cannot be stopped, or the keys only just fell to it, nothing is selected: Enter must stop
    /// neither another card nor everything in its place.
    fn open_stop(&mut self, now: Instant) {
        let fell = self.home.cards_focused() && !self.home.on_cards && self.row_is_new(now);
        let row = self.home.meant_card();
        let row = row.map(|(goal, id)| stop::card_row(goal, id));
        self.open_over(Page::Stop, now);
        if fell {
            self.row = NO_ROW;
            self.tell(T::Changed);
        } else if row.is_some() {
            self.picked = row;
            self.keep_row(None, now);
            // It never stood on this page.
            self.gone_at = None;
        }
    }

    /// Whether the rows of the home are on the screen: no page, menu or line hides them. In a wide
    /// window they stand beside the work of a card.
    fn rows_shown(&self) -> bool {
        self.home.page() == HomePage::Home
            && !self.goal_page
            && self.compose.is_none()
            && self.palette.is_none()
            && (self.over.is_empty() || self.beside_home(self.size.get().0))
    }

    /// Notice when the feed of the home put another row under the selection. Out of sight nobody
    /// can read it, so the time counts from when the home is on the screen again.
    pub(super) fn see_rows(&mut self, now: Instant) {
        let shown = self.rows_shown();
        if shown {
            self.home.see_loss();
        }
        // What the home shows first has not changed for anyone.
        let first = !self.home_seen;
        self.home_seen |= shown && self.home.source == Source::Snapshot;
        if (shown || first) && self.home.take_moved() {
            self.row_since = Some(now);
        }
    }

    /// Whether the selection became another one too short ago for a key to be meant for it.
    fn row_is_new(&mut self, now: Instant) -> bool {
        self.see_rows(now);
        self.row_since
            .is_some_and(|at| now.saturating_duration_since(at) < SETTLE)
    }

    /// Run a key of the selected row. `false` leaves the key to the home itself.
    pub(super) fn act_on_home(&mut self, code: KeyCode, now: Instant) -> bool {
        use KeyCode::{Down, PageDown, PageUp, Tab, Up};
        let fell = self.home.cards_focused() && !self.home.on_cards;
        if fell && matches!(code, Up | Down | PageUp | PageDown | Tab) {
            // Without a row the person can only choose a card here, so the next Enter is meant
            // for it. With rows left, `Tab` leads back to one that may be new. A row that went
            // without being drawn yet still counts: `see_rows` notes it afterwards.
            self.row_since = None;
        }
        let off = self.home.chose_card && self.home.has_rows() && !self.home.cards_focused();
        let moves = matches!(code, Up | Down | PageUp | PageDown);
        if off && (moves || code == Tab && !self.home.has_cards()) && self.row_is_new(now) {
            // It was meant for the cards, which had the keys until this row came.
            self.tell(T::Changed);
            return true;
        }
        let Some(name) = running::key_name(code).filter(|n| ROW_KEYS.contains(&n.as_str())) else {
            return false;
        };
        if name == "x" && self.home.closable().is_some() {
            // The next press may act on the row, so it must not be the same one held down.
            self.press(code, self.home.selected, now);
            self.home.close_banner();
            self.repaint(now);
            return true;
        }
        if self.home.cards_focused() {
            if name == "enter" {
                // The keys fell to the cards when the last row went. Enter was meant for it.
                if fell && self.row_is_new(now) {
                    self.tell(T::Changed);
                    return true;
                }
                self.press(code, 0, now);
                match self.act_of_card() {
                    Ok(act) => return self.run_act(act, code, now),
                    Err(why) => self.tell(why),
                }
            }
            return true;
        }
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        if self.home.selected_row().is_none() || (!writable && name != "enter") {
            return false;
        }
        // The key was meant for the row that was drawn before.
        if self.row_is_new(now) {
            self.tell(T::Changed);
            return true;
        }
        let (Some(s), Some(row)) = (self.snapshot(), self.home_row()) else {
            // The home can be drawn from an older or a newer reading than the connection's.
            if self.frame.is_some() {
                self.tell(T::Changed);
            }
            return self.frame.is_some();
        };
        let Some(act) = self.act_of(s, row, &name) else {
            return false;
        };
        if !self.home.names(&name) {
            self.tell(T::Widen);
            return true;
        }
        self.press(code, self.home.selected, now);
        self.run_act(act, code, now)
    }

    /// `false` leaves the key to the home itself.
    fn run_act(&mut self, act: Act, code: KeyCode, now: Instant) -> bool {
        match act {
            Act::Read => return false,
            Act::Page { goal, row, press } => {
                self.show(goal, now);
                self.picked = row;
                if self.picked.is_some() {
                    self.keep_row(None, now);
                    self.row_shown.set(true);
                }
                if press {
                    self.act_on_page(code, now);
                }
            }
            Act::Hold { goal, row } => {
                self.show(goal, now);
                // It was opened from no row of that page.
                self.open.push((row, NO_ROW, None));
            }
            Act::Run(step) => self.run_step(step, now),
            Act::Over(page) => self.open_over(page, now),
        }
        true
    }

    /// What Enter does to the selected card: show the work of its attempt, or lead to what holds
    /// it. The home can be drawn from an older reading, so the card is looked up again.
    fn act_of_card(&self) -> Result<Act, T> {
        let (Some(s), Some((goal, id))) = (self.snapshot(), self.home.selected_card()) else {
            return Err(T::RowGone);
        };
        let mut cards = s.cards.iter();
        let card = cards.find(|c| c.card_id == *id && c.goal_id == *goal);
        let card = card.ok_or(T::RowGone)?;
        if let Some(page) = peek::page_of(card) {
            return Ok(Act::Over(page));
        }
        let holds = |i: &&TodoItem| {
            let target = i.target.as_ref();
            i.kind == TodoKind::Unhold
                && target.is_some_and(|t| t.kind == Kind::Card && t.id == *id)
        };
        let row = s.todo.decide_now.iter().chain(&s.todo.fyi).find(holds);
        row.and_then(|row| self.open_of(s, row)).ok_or(T::PeekNone)
    }

    fn enter_on_card(&self) -> Option<String> {
        let l = self.locale();
        let does = match self.act_of_card().ok()? {
            Act::Over(_) => T::CardPeek,
            _ => T::RowOpen,
        };
        Some(format!("Enter {}", does.text(l)))
    }

    /// Leave the pages over the home for its most urgent row. Nothing is sent: the person has not
    /// read that row yet.
    pub(super) fn go_urgent(&mut self, now: Instant) {
        let first = self
            .snapshot()
            .and_then(|s| Some(decide_order(s).first()?.item_id.clone()));
        let Some(id) = first else { return };
        self.close_all_over();
        self.goal_page = false;
        self.home.select_item(&id);
        self.notice = None;
        self.repaint(now);
    }

    /// The keys of the card table: `Tab` leads there and back.
    pub(super) fn card_keys(&self) -> String {
        let l = self.locale();
        if !self.home.has_cards() {
            return String::new();
        }
        if !self.home.cards_focused() {
            return T::HomeToCards.text(l).into();
        }
        let rows = self.home.has_rows().then(|| T::HomeToRows.text(l).into());
        let keys: Vec<String> = self.enter_on_card().into_iter().chain(rows).collect();
        keys.join(" · ")
    }

    /// The keys of the home that work now, for its bottom row. The last ones get room first.
    pub(super) fn quick_keys(&self) -> Vec<&'static str> {
        let l = self.locale();
        let Some(frame) = &self.frame else {
            return Vec::new();
        };
        let mut keys = vec![T::HomeEvents, T::HomeSummaries];
        if frame.writable() {
            keys.push(T::HomeStop);
            let s = &frame.snapshot;
            if matches!(running::pause(s), Step::Send(_)) {
                keys.push(match s.engine.state {
                    EngineState::Running => T::HomePause,
                    _ => T::HomeResume,
                });
            }
        }
        keys.push(T::HomeFind);
        keys.into_iter().map(|key| key.text(l)).collect()
    }

    /// Whether Enter on the selected row is refused here: it asks the engine for something. What
    /// it copies or opens needs no right.
    pub(super) fn enter_refused(&self) -> bool {
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        let row = self.snapshot().zip(self.home_row());
        let act = row.and_then(|(s, row)| self.act_of(s, row, "enter"));
        !writable && matches!(act, Some(Act::Run(Step::Send(_))))
    }

    /// The keys of the selected row, for the home to draw. Only what a press here does.
    pub(super) fn row_keys(&self) -> Vec<(&'static str, String)> {
        let l = self.locale();
        if self.home.cards_focused() {
            let enter = self.enter_on_card().into_iter();
            return enter.map(|text| ("enter", text)).collect();
        }
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        let (Some(s), Some(row)) = (self.snapshot(), self.home_row()) else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        let closes = self.home.closable().is_some();
        for name in ROW_KEYS.into_iter().filter(|n| writable || *n == "enter") {
            if name == "x" && closes {
                continue;
            }
            let Some(act) = self.act_of(s, row, name) else {
                continue;
            };
            let spec = row.actions.iter().find(|a| a.key == name);
            let text = match (&act, spec) {
                (Act::Read, _) => T::RowRead.text(l).into(),
                (Act::Page { press: false, .. } | Act::Hold { .. } | Act::Over(_), _) => {
                    T::RowOpen.text(l).into()
                }
                (_, Some(spec)) => running::act_name(l, spec),
                (_, None) => continue,
            };
            let shown = if name == "enter" { "Enter" } else { name };
            keys.push((name, format!("{shown} {text}")));
        }
        keys
    }
}
