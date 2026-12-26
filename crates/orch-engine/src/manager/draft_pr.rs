//! Landing as a draft pull request (DESIGN.md §25.6): what the person chose, their approval of a
//! push that everyone can read (§6.1 interpretation D), and what became of it.
//!
//! The goal goes to its branch in the person's repository as in a branch landing, on the manager
//! thread. The push and the pull request go on beside it ([`DraftPrs`]), and what is under way is
//! in the database, so the next manager goes on with it.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use orch_contract::{
    Banner, LandingStateKind, LandingTarget, MessageKey, MessageRef, Scalar, UxEventBody,
};
use orch_store::work::RepoRow;
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, v4, work};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::engine::event;
use super::finish::{self, End, Start};
use super::landing::{self, LandingOutcome};
use super::remote::{Found, Order, Published, Remote, Why};
use crate::clean::clean_text;
use crate::events::Level;
use crate::phase0::folder::FolderGuard;
use crate::redact::redact;
use crate::stacks::Tools;
use crate::uxview::briefing::{decode_raw_briefing, refresh_landing};

/// How often the remote is looked at while a goal needs to know, and how soon again while the
/// person can put right what is missing.
const LOOK_EVERY_S: f64 = 600.0;
const LOOK_SOON_S: f64 = 60.0;
const TITLE_MAX: usize = 72;
const SAID_MAX: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    /// Everyone can read the remote: the push waits for the person's approval.
    Asked,
    /// It is being pushed and opened.
    Going,
    Open,
    Failed,
}

/// The draft pull request of a goal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Draft {
    pub stage: Stage,
    pub order: Order,
    /// Its row in `landings`, once it is under way.
    landing: Option<i64>,
    /// The commit orch last pushed to the branch.
    pub pushed: Option<String>,
    /// The address of the pull request, once one was opened.
    pub url: Option<String>,
    /// Why the last try failed.
    pub why: Option<Why>,
    pub at: f64,
}

fn found_key(repo_id: &str) -> String {
    format!("repo:{repo_id}:remote")
}

fn key(goal_id: &str) -> String {
    format!("draft_pr:{goal_id}")
}

fn stored<T: serde::de::DeserializeOwned>(
    conn: &Connection,
    key: &str,
) -> Result<Option<T>, StoreError> {
    Ok(read::kv_get(conn, key)?.and_then(|v| serde_json::from_value(v).ok()))
}

fn store(
    tx: &Transaction<'_>,
    key: &str,
    value: &impl Serialize,
    now: f64,
) -> Result<(), StoreError> {
    let value = serde_json::to_value(value)
        .map_err(|_| StoreError::Invalid("cannot record the draft pull request"))?;
    kv_set(tx, key, &value, now)
}

/// Take back what was asked. What an earlier push left on the remote stays known.
fn withdraw(tx: &Transaction<'_>, goal_id: &str, draft: Draft, now: f64) -> Result<(), StoreError> {
    if draft.pushed.is_some() {
        let open = Draft {
            stage: Stage::Open,
            ..draft
        };
        return store(tx, &key(goal_id), &open, now);
    }
    tx.execute("DELETE FROM kv WHERE key = ?1", [key(goal_id)])?;
    Ok(())
}

/// The remote of `repo_id` as it was last seen; `None` before the first look.
pub(crate) fn found(conn: &Connection, repo_id: &str) -> Result<Option<Found>, StoreError> {
    stored(conn, &found_key(repo_id))
}

pub(crate) fn of_goal(conn: &Connection, goal_id: &str) -> Result<Option<Draft>, StoreError> {
    stored(conn, &key(goal_id))
}

/// Whether the landing menu of `goal_id` offers a draft pull request, and the code of why not,
/// marked when the last try failed too, or else of what went wrong with that try.
pub(crate) fn offer(
    conn: &Connection,
    goal_id: &str,
) -> Result<(bool, Option<String>), StoreError> {
    let Some(goal) = read::get_goal(conn, goal_id)? else {
        return Ok((false, None));
    };
    let failed = of_goal(conn, goal_id)?.and_then(|d| d.why);
    let why_not = if v4::single_judges(conn)?.contains_key(goal_id) {
        Some(Why::OneJudge)
    } else {
        match found(conn, &goal.repo_id)? {
            Some(found) => found.why_not,
            None => return Ok((false, None)),
        }
    };
    let said = match (why_not, failed) {
        (Some(why), None) => Some(why.code()),
        (Some(why), Some(_)) => Some(why.code_after_a_try()),
        // It is gone by now, so its own words would not be true any more.
        (None, Some(why)) if why.seen_by_looking() => Some(Why::NotReady.code()),
        (None, failed) => failed.map(Why::code),
    };
    Ok((why_not.is_none(), said))
}

/// Whether a push of `repo_id` is under way.
pub(crate) fn under_way(conn: &Connection, repo_id: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM landings WHERE repo_id = ?1 AND state = 'landing')",
        [repo_id],
        |r| r.get(0),
    )?)
}

/// What a draft pull request of the goal would push now, and where. `None` when none can be
/// opened, or git cannot tell.
pub(crate) fn order(
    conn: &Connection,
    start: &Start,
    guard: &FolderGuard,
) -> Result<Option<Order>, StoreError> {
    let Some(found) = found(conn, &start.repo.id)?.filter(|f| f.why_not.is_none()) else {
        return Ok(None);
    };
    let (Some(remote), Some(slug)) = (found.remote, found.slug) else {
        return Ok(None);
    };
    let base = start.repo.default_branch.clone();
    let before = of_goal(conn, start.goal_id())?;
    let pushed = before
        .filter(|d| (&d.order.slug, &d.order.branch) == (&slug, &start.branch))
        .and_then(|d| d.pushed);
    let known = format!("refs/remotes/{remote}/{base}");
    let request = start.request(LandingTarget::DraftPr, guard);
    let to_push = landing::to_push(&request, pushed.as_deref(), &known);
    Ok(to_push.map(|(sha, commits)| Order {
        remote,
        slug,
        public: found.public != Some(false),
        branch: start.branch.clone(),
        base,
        sha,
        commits,
    }))
}

/// The question of the confirmation (§27.5 `op_label`).
pub(crate) fn question(order: &Order) -> MessageRef {
    let commits = i64::try_from(order.commits).unwrap_or(i64::MAX);
    finish::said(
        MessageKey::ConfirmLandingDraftPr,
        [
            ("commits", Scalar::Int(commits)),
            ("ref", Scalar::Str(order.place())),
        ],
    )
}

/// The person chose the draft pull request for `start`. One that everyone can read waits for
/// their approval as an external action; any other goes on.
pub(crate) fn choose(
    conn: &mut Connection,
    start: &Start,
    guard: &FolderGuard,
    now: f64,
) -> Result<(End, Vec<UxEventBody>), StoreError> {
    let Some(order) = order(conn, start, guard)? else {
        return Ok((End::NotOffered, Vec::new()));
    };
    if !order.public {
        return begin(conn, start, order, guard, now);
    }
    let asked = next(conn, start.goal_id(), Stage::Asked, order, now)?;
    orch_store::write(conn, |tx| store(tx, &key(start.goal_id()), &asked, now))?;
    Ok((End::Accepted, Vec::new()))
}

/// The draft pull request of the goal that waits for approval, if one does.
pub(crate) fn asked(conn: &Connection, goal_id: &str) -> Result<Option<Draft>, StoreError> {
    Ok(of_goal(conn, goal_id)?.filter(|d| d.stage == Stage::Asked))
}

/// The person approved what was asked. `None` when it would push something else by now: the
/// row then asks about that.
pub(crate) fn approve(
    conn: &mut Connection,
    goal_id: &str,
    guard: &FolderGuard,
    now: f64,
) -> Result<Option<(End, Vec<UxEventBody>)>, StoreError> {
    let (Some(draft), Some(start)) = (asked(conn, goal_id)?, Start::of(conn, goal_id, guard)?)
    else {
        return Ok(None);
    };
    let start = start.on(conn, &draft.order.branch)?;
    match order(conn, &start, guard)? {
        Some(order) if order == draft.order => begin(conn, &start, order, guard, now).map(Some),
        Some(order) => {
            let asked = Draft {
                order,
                at: now,
                ..draft
            };
            orch_store::write(conn, |tx| store(tx, &key(goal_id), &asked, now))?;
            Ok(None)
        }
        None => {
            orch_store::write(conn, |tx| withdraw(tx, goal_id, draft, now))?;
            Ok(None)
        }
    }
}

/// The person did not approve it: nothing left this computer.
pub(crate) fn reject(conn: &mut Connection, goal_id: &str, now: f64) -> Result<(), StoreError> {
    let asked = asked(conn, goal_id)?;
    orch_store::write(conn, |tx| {
        asked.map_or(Ok(()), |draft| withdraw(tx, goal_id, draft, now))
    })
}

/// The record of `order`, which keeps what an earlier one left on the same branch.
fn next(
    conn: &Connection,
    goal_id: &str,
    stage: Stage,
    order: Order,
    now: f64,
) -> Result<Draft, StoreError> {
    let same = |d: &Draft| (&d.order.slug, &d.order.branch) == (&order.slug, &order.branch);
    let before = of_goal(conn, goal_id)?.filter(same);
    let (pushed, url) = before.map_or((None, None), |d| (d.pushed, d.url));
    Ok(Draft {
        stage,
        order,
        landing: None,
        pushed,
        url,
        why: None,
        at: now,
    })
}

/// Put the goal on its branch and write down that it is to be pushed.
fn begin(
    conn: &mut Connection,
    start: &Start,
    order: Order,
    guard: &FolderGuard,
    now: f64,
) -> Result<(End, Vec<UxEventBody>), StoreError> {
    let draft_pr = LandingTarget::DraftPr;
    match landing::land(&start.request(LandingTarget::Branch, guard)) {
        Err(why) => return Ok((End::Refused(why), Vec::new())),
        Ok(LandingOutcome::BranchDiverged {
            ref_name,
            suggested_ref,
            ..
        }) => {
            let mut events = orch_store::write(conn, |tx| {
                // An approval of this branch can never be carried out: the menu has another name.
                if let Some(draft) = asked(tx, start.goal_id())? {
                    withdraw(tx, start.goal_id(), draft, now)?;
                }
                finish::record(tx, start, &[(draft_pr, ref_name.clone(), None)], now)
            })?;
            events.push(finish::branch_moved(
                start.goal_id(),
                ref_name,
                suggested_ref,
            ));
            return Ok((End::BranchMoved, events));
        }
        Ok(_) => {}
    }
    let mut going = next(conn, start.goal_id(), Stage::Going, order, now)?;
    let seq = orch_store::write(conn, |tx| {
        going.landing = Some(v4::insert_landing(
            tx,
            &v4::NewLanding {
                goal_id: start.goal_id(),
                repo_id: &start.repo.id,
                target: draft_pr.as_str(),
                branch: &going.order.branch,
                remote: Some(&going.order.remote),
                sha: Some(&going.order.sha),
                state: LandingStateKind::Landing.as_str(),
                undo_of_merge_id: None,
                now,
            },
        )?);
        store(tx, &key(start.goal_id()), &going, now)?;
        refresh_landing(tx, start.goal_id())?;
        Ok(v4::list_landings(tx, start.goal_id())?.len())
    })?;
    let told = told(start.goal_id(), seq, LandingStateKind::Landing);
    Ok((End::Accepted, vec![told]))
}

fn told(goal_id: &str, seq: usize, state: LandingStateKind) -> UxEventBody {
    UxEventBody::Landing {
        goal_id: goal_id.to_owned(),
        landing_seq: i64::try_from(seq).unwrap_or(i64::MAX),
        target: LandingTarget::DraftPr,
        state,
    }
}

/// The end of what git or gh said, without secrets.
fn tail(said: &str) -> String {
    let said = clean_text(&redact(said.trim()));
    let skip = said.chars().count().saturating_sub(SAID_MAX);
    said.chars().skip(skip).collect()
}

/// Write down how the push of `goal_id` ended. The events tell the screens.
fn settle(
    conn: &mut Connection,
    goal_id: &str,
    published: Published,
    guard: &FolderGuard,
    now: f64,
) -> Result<Vec<UxEventBody>, StoreError> {
    let Some(mut draft) = of_goal(conn, goal_id)?.filter(|d| d.stage == Stage::Going) else {
        return Ok(Vec::new());
    };
    let mut said = String::new();
    let (state, pushed) = match published {
        Published::Stopped => return Ok(Vec::new()),
        Published::Open(url) => {
            draft.stage = Stage::Open;
            draft.url = Some(url);
            (LandingStateKind::Landed, true)
        }
        Published::Failed {
            why,
            pushed,
            said: last,
        } => {
            said = last;
            draft.stage = Stage::Failed;
            draft.why = Some(why);
            (LandingStateKind::Failed, pushed)
        }
    };
    if pushed {
        draft.pushed = Some(draft.order.sha.clone());
    }
    draft.at = now;
    let seq = orch_store::write(conn, |tx| {
        if let Some(row) = draft.landing {
            v4::update_landing_state(tx, row, state.as_str(), None, now)?;
        }
        store(tx, &key(goal_id), &draft, now)?;
        if let Some(why) = draft.why {
            let goal = read::get_goal(tx, goal_id)?;
            let log = json!({
                "state": goal.map(|g| g.state), "landing": "failed", "reason": why.code(),
                "pushed": pushed, "detail": tail(&said),
            });
            event(
                tx,
                "goal_state",
                Level::Warn,
                &[("goal", goal_id)],
                log,
                now,
            )?;
        } else {
            v4::set_goal_phase(tx, goal_id, "landed", now)?;
        }
        refresh_landing(tx, goal_id)?;
        Ok(v4::list_landings(tx, goal_id)?.len())
    })?;
    let mut events = vec![told(goal_id, seq, state)];
    if let Some(url) = draft.url.filter(|_| draft.stage == Stage::Open) {
        let opened = [("ref", Scalar::Str(url))];
        let message = finish::said(MessageKey::BriefLandingDoneDraftPr, opened);
        events.push(finish::banner(goal_id, message.clone(), None));
        // What an undo had left there is where the goal is again.
        events.push(on_remote(goal_id, message, Some(now)));
    }
    if draft.why == Some(Why::BranchTaken)
        && let Some(start) = Start::of(conn, goal_id, guard)?
    {
        let free = landing::next_branch(Path::new(&start.repo.source_path), goal_id);
        events.push(finish::branch_moved(goal_id, draft.order.branch, free));
    }
    Ok(events)
}

/// What an undo of the goal leaves on the remote, where orch deletes nothing: the pull request,
/// or the branch when none was opened. `None` for a goal that was not pushed.
pub(crate) fn left_there(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<UxEventBody>, StoreError> {
    let pushed = of_goal(conn, goal_id)?.filter(|d| d.pushed.is_some());
    Ok(pushed.map(|draft| {
        let (key, place) = match draft.url {
            Some(url) => (MessageKey::BriefLandingDoneDraftPr, url),
            None => (MessageKey::BriefLandingDoneBranch, draft.order.place()),
        };
        on_remote(
            goal_id,
            finish::said(key, [("ref", Scalar::Str(place))]),
            None,
        )
    }))
}

/// The one banner about what is on the remote although an undo took the goal back here.
fn on_remote(goal_id: &str, message: MessageRef, expires_at: Option<f64>) -> UxEventBody {
    UxEventBody::Banner {
        banner: Banner {
            banner_id: format!("remote:{goal_id}"),
            kind: "landing_remote".to_owned(),
            message,
            expires_at,
        },
    }
}

/// The title and the body of the pull request, from what the engine knows. The title is the
/// person's own first line. Of what models wrote there are only the titles of the cards, which
/// the commits carry too, marked and where GitHub reads no mention or link in them.
fn words(conn: &Connection, goal_id: &str, order: &Order) -> Result<(String, String), StoreError> {
    let line = |text: &str, max: usize| -> String {
        let text = clean_text(&redact(text));
        let line = text.lines().map(str::trim).find(|l| !l.is_empty());
        line.unwrap_or_default().chars().take(max).collect()
    };
    let goal = read::get_goal(conn, goal_id)?;
    let mut title = line(goal.as_ref().map_or("", |g| &g.prompt), TITLE_MAX);
    if title.is_empty() {
        title = format!("orch {goal_id}");
    }
    let mut body = format!(
        "Opened by orch as a draft, for goal {goal_id}.\n\n- Commit: {}\n",
        order.sha
    );
    let briefing = match v4::latest_goal_briefing_id(conn, goal_id)? {
        Some(id) => v4::get_raw_briefing(conn, &id)?
            .as_ref()
            .and_then(decode_raw_briefing),
        None => None,
    };
    if let Some(stats) = briefing.map(|b| b.stats) {
        body += &format!(
            "- Cards merged: {}/{}\n",
            stats.cards_done, stats.cards_total
        );
        body += &format!("- Cards whose checks passed: {}\n", stats.checks_passed);
        if let Some(size) = stats.change_size {
            let (files, added, removed) = (size.files, size.added, size.removed);
            body += &format!("- Files changed: {files} (+{added} -{removed})\n");
        }
    }
    let cards = read::list_cards(
        conn,
        read::CardFilter {
            goal_id: Some(goal_id),
            ..read::CardFilter::default()
        },
    )?;
    let merged = cards.iter().filter(|c| c.state == "merged");
    let titles: Vec<String> = merged
        .map(|c| {
            let title = line(c.spec["title"].as_str().unwrap_or_default(), 200);
            format!("{} {}", c.id, title.replace('`', "'"))
        })
        .collect();
    if !titles.is_empty() {
        body += "\nCards, with titles that a model wrote:\n\n```text\n";
        body += &titles.join("\n");
        body += "\n```\n";
    }
    Ok((title, body))
}

struct Job<T> {
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<T>,
}

impl<T: Send + 'static> Job<T> {
    fn start(
        tools: &Tools,
        repo: RepoRow,
        guard: &FolderGuard,
        work: impl FnOnce(&Remote<'_>) -> T + Send + 'static,
    ) -> std::io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let (ended, tools, guard) = (Arc::clone(&cancel), tools.clone(), guard.clone());
        let thread = std::thread::Builder::new()
            .name("orch-remote".to_owned())
            .spawn(move || {
                work(&Remote {
                    tools: &tools,
                    repo: &repo,
                    guard: &guard,
                    cancel: &ended,
                    said: RefCell::default(),
                })
            })?;
        Ok(Self { cancel, thread })
    }
}

/// What asks and changes the person's remote beside the manager, one of each at a time.
#[derive(Default)]
pub(super) struct DraftPrs {
    look: Option<Job<Found>>,
    push: Option<(String, Job<Published>)>,
    /// When to look at the remote again; `None` before the first look.
    look_at: Option<f64>,
}

impl Drop for DraftPrs {
    fn drop(&mut self) {
        self.cancel();
        if let Some(look) = self.look.take() {
            let _ = look.thread.join();
        }
        if let Some((_, push)) = self.push.take() {
            let _ = push.thread.join();
        }
    }
}

/// What a step of [`DraftPrs`] needs besides the database.
pub(super) struct Context<'a> {
    pub repo: &'a str,
    pub tools: &'a Tools,
    pub guard: &'a FolderGuard,
}

impl DraftPrs {
    /// Whether a push goes on. A look is no work of anybody's.
    pub(super) fn busy(&self) -> bool {
        self.push.is_some()
    }

    /// End what goes on. A push that was not over goes on in the next manager.
    pub(super) fn cancel(&self) {
        for cancel in [
            self.look.as_ref().map(|j| &j.cancel),
            self.push.as_ref().map(|(_, j)| &j.cancel),
        ]
        .into_iter()
        .flatten()
        {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Take what has ended and, when `go_on`, start what is due. Never waits. Returns whether
    /// anything changed, and what the screens hear.
    pub(super) fn step(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        go_on: bool,
        now: f64,
    ) -> Result<(bool, Vec<UxEventBody>), StoreError> {
        if orch_store::user_version(conn)? < 4 {
            return Ok((false, Vec::new()));
        }
        let mut events = Vec::new();
        let mut changed = false;
        if let Some((goal_id, job)) = self.push.take_if(|(_, job)| job.thread.is_finished()) {
            // A push whose thread fell over may have gone through: the next one looks.
            let ended = job.thread.join().unwrap_or(Published::Failed {
                why: Why::PushFailed,
                pushed: false,
                said: String::new(),
            });
            if matches!(ended, Published::Failed { .. }) {
                self.look_at = Some(now);
            }
            events = settle(conn, &goal_id, ended, cx.guard, now)?;
            changed = true;
        }
        if let Some(job) = self.look.take_if(|job| job.thread.is_finished())
            && !job.cancel.load(Ordering::Relaxed)
            && let Ok(found) = job.thread.join()
        {
            let soon = found.why_not.is_some_and(Why::may_pass);
            self.look_at = Some(now + if soon { LOOK_SOON_S } else { LOOK_EVERY_S });
            if self::found(conn, cx.repo)?.as_ref() != Some(&found) {
                orch_store::write(conn, |tx| store(tx, &found_key(cx.repo), &found, now))?;
            }
            changed |= super::planning::offer_landing(conn, cx.repo, now)?;
        }
        if !go_on {
            return Ok((changed, events));
        }
        changed |= self.start(conn, cx, now)?;
        Ok((changed, events))
    }

    fn start(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        now: f64,
    ) -> Result<bool, StoreError> {
        let mut changed = false;
        for (goal_id, phase, draft) in drafts(conn, cx.repo)? {
            let lands = matches!(phase.as_str(), "briefing" | "seed_only");
            if draft.stage == Stage::Asked && !lands {
                // The goal went on or landed somewhere else, and with it what was asked.
                orch_store::write(conn, |tx| withdraw(tx, &goal_id, draft, now))?;
                changed = true;
                continue;
            }
            if draft.stage == Stage::Going
                && self.push.is_none()
                && let Some(repo) = work::get_repo(conn, cx.repo)?
            {
                let (title, body) = words(conn, &goal_id, &draft.order)?;
                let push = move |remote: &Remote<'_>| remote.publish(&draft.order, &title, &body);
                let job = Job::start(cx.tools, repo, cx.guard, push)
                    .map_err(|_| StoreError::Invalid("cannot start the push thread"))?;
                self.push = Some((goal_id, job));
                changed = true;
            }
        }
        if self.look.is_none()
            && self.push.is_none()
            && self.look_at.is_none_or(|at| now >= at)
            && wanted(conn, cx.repo)?
            && let Some(repo) = work::get_repo(conn, cx.repo)?
        {
            let job = Job::start(cx.tools, repo, cx.guard, |remote| remote.look())
                .map_err(|_| StoreError::Invalid("cannot start the thread that asks gh"))?;
            self.look = Some(job);
        }
        Ok(changed)
    }
}

/// The draft pull requests of `repo` with the phases of their goals.
fn drafts(conn: &Connection, repo: &str) -> Result<Vec<(String, String, Draft)>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT g.id, COALESCE(g.phase, ''), kv.value FROM goals g \
         JOIN kv ON kv.key = 'draft_pr:' || g.id WHERE g.repo_id = ?1 ORDER BY g.id",
    )?;
    let rows = stmt.query_map([repo], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let rows: Vec<(String, String, String)> = rows.collect::<Result<_, _>>()?;
    let read = |(id, phase, value): (String, String, String)| {
        let value: Value = serde_json::from_str(&value).ok()?;
        Some((id, phase, serde_json::from_value(value).ok()?))
    };
    Ok(rows.into_iter().filter_map(read).collect())
}

/// Whether a goal of `repo` has a landing to choose now or on screen 1.
fn wanted(conn: &Connection, repo: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM goals WHERE repo_id = ?1 \
         AND phase IN ('intake', 'questioning', 'blueprint', 'briefing', 'seed_only'))",
        [repo],
        |r| r.get(0),
    )?)
}
