//! The rows of what keeps work from its routes (§26.4), one for each cause however many cards
//! wait for it.

use std::collections::BTreeMap;

use orch_contract::ids::Kind;
use orch_contract::{
    ActionKind, ActionSpec, ChoiceOption, ConfirmNeed, Level, MessageKey, MessageRef, ParamSpec,
    PlainMessageRef, RouteSkip, Scalar, TargetRef, TextOrigin, TodoItem, TodoKind, Urgency,
};
use orch_store::{Connection, StoreError, read, work};

use super::{action, copy_command, item_id, message, open_screen, row};
use crate::hold_actions::{DRIFT_REASON, UPGRADE_REASON, leak_disabled};
use crate::manager::logins::waits_for_login;
use crate::manager::worker_failure::{MODEL_GONE_REASON, REFUSED_REASON};
use crate::manager::{applied, runtime, stall};
use crate::router::{Offering, lacks_cross_verifier, same_model};
use crate::uxview::shown;

/// A configured route that is off, and since when.
struct Off {
    id: String,
    harness: String,
    reason: String,
    since: f64,
    /// Off after a leak: neither a login nor a key of these rows turns it on.
    leaked: bool,
}

fn routes_off(conn: &Connection) -> Result<Vec<Off>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, harness, COALESCE(disabled_reason, ''), updated_at FROM offerings \
         WHERE in_config = 1 AND disabled = 1 ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Off {
            id: r.get(0)?,
            harness: r.get(1)?,
            reason: r.get(2)?,
            since: r.get(3)?,
            leaked: false,
        })
    })?;
    let mut off = Vec::new();
    for route in rows {
        let mut route = route?;
        route.leaked = leak_disabled(conn, &route.id)?;
        off.push(route);
    }
    Ok(off)
}

/// A CLI that none of its routes uses any more.
struct Stopped<'a> {
    since: f64,
    routes: Vec<&'a str>,
    /// What its routes are off for when the vendor wants a newer version.
    outdated: Option<&'a str>,
}

/// The rows at `now`. `waits_since`: since when some work finds no route that takes it.
pub(in crate::uxview) fn rows(
    conn: &Connection,
    waits_since: Option<f64>,
    now: f64,
) -> Result<Vec<TodoItem>, StoreError> {
    let off = routes_off(conn)?;
    let mut logins: BTreeMap<&str, f64> = BTreeMap::new();
    let mut stopped: BTreeMap<&str, Stopped> = BTreeMap::new();
    for o in off.iter().filter(|o| !o.leaked) {
        if waits_for_login(&o.reason) {
            let since = logins.entry(&o.harness).or_insert(o.since);
            *since = since.min(o.since);
            continue;
        }
        let outdated = o.reason.starts_with(UPGRADE_REASON);
        if outdated || o.reason.starts_with(DRIFT_REASON) {
            let cli = stopped.entry(&o.harness).or_insert(Stopped {
                since: o.since,
                routes: Vec::new(),
                outdated: None,
            });
            cli.since = cli.since.min(o.since);
            cli.routes.push(&o.id);
            cli.outdated = cli.outdated.or(outdated.then_some(&o.reason));
        }
    }
    let logins = logins
        .into_iter()
        .map(|(harness, since)| login_row(harness, since));
    let stopped = stopped
        .into_iter()
        .map(|(harness, cli)| stopped_row(harness, &cli));
    let baselines = stall::unusable_baselines(conn)?;
    let baselines = baselines
        .iter()
        .map(|(repo, since)| baseline_row(conn, repo, *since))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(logins
        .chain(stopped)
        .chain(judge_row(conn, &off)?)
        .chain(baselines)
        .chain(off.iter().filter_map(off_row))
        .chain(limits_row(conn, waits_since, now)?)
        .chain(credits_rows(conn, now)?)
        .collect())
}

/// A row that only tells something.
fn told(kind: TodoKind, about: &str, title: MessageKey, arg: Option<(&str, &str)>) -> TodoItem {
    let args: Vec<_> = arg
        .iter()
        .map(|(name, value)| (*name, Scalar::Str((*value).to_owned())))
        .collect();
    let mut item = row(
        item_id(kind, about),
        kind,
        Level::Warn,
        None,
        message(title, &args, Vec::new()),
        0.0,
        Vec::new(),
    );
    item.urgency = Urgency::Fyi;
    item
}

/// A route the manager switched off by itself (§27.4 `route_off`). A lost login and a CLI that
/// stopped have a row for all their routes, and the person knows what they switched off.
fn off_row(route: &Off) -> Option<TodoItem> {
    let why = match route.reason.as_str() {
        _ if route.leaked => MessageKey::RouteOffSecretLeaked,
        REFUSED_REASON => MessageKey::RouteOffContentRefused,
        MODEL_GONE_REASON => MessageKey::RouteOffModelGone,
        _ => return None,
    };
    let id = route.id.as_str();
    let title = MessageKey::TodoOfferingOffTitle;
    let mut item = told(TodoKind::OfferingOff, id, title, Some(("offering_id", id)));
    item.created_at = route.since;
    // One off after a leak is not turned on from here.
    if !route.leaked {
        item.actions = vec![turn_on(&[id])];
    }
    item.route_off = Some(RouteSkip {
        vendor: None,
        offering_id: id.to_owned(),
        reason: message(why, &[], Vec::new()),
    });
    Some(item)
}

/// Work waits, and no account that could take it has any of its limit left.
fn limits_row(
    conn: &Connection,
    waits_since: Option<f64>,
    now: f64,
) -> Result<Option<TodoItem>, StoreError> {
    let Some(since) = waits_since else {
        return Ok(None);
    };
    let Some(back) = applied::limits_reached(conn, now)? else {
        return Ok(None);
    };
    let back = back.map(|at| crate::uxview::local_time(at, now));
    let title = match back {
        Some(_) => MessageKey::TodoLimitsExhaustedTitle,
        None => MessageKey::TodoLimitsExhaustedUnknownTitle,
    };
    let arg = back.as_deref().map(|at| ("resets_local", at));
    let mut item = told(TodoKind::LimitsExhausted, "all", title, arg);
    item.created_at = since;
    Ok(Some(item))
}

/// The CLIs whose account goes on with bought credits past its plan (§12).
fn credits_rows(conn: &Connection, now: f64) -> Result<Vec<TodoItem>, StoreError> {
    let mut since: BTreeMap<String, f64> = BTreeMap::new();
    for (harness, at) in applied::on_credits(conn, now)? {
        let first = since.entry(harness).or_insert(at);
        *first = first.min(at);
    }
    let rows = since.into_iter().map(|(harness, at)| {
        let arg = Some(("harness", harness.as_str()));
        let title = MessageKey::TodoPaidCreditsTitle;
        let mut item = told(TodoKind::PaidCredits, &harness, title, arg);
        item.created_at = at;
        item
    });
    Ok(rows.collect())
}

/// The repository's own tests cannot run on its main branch: `Enter` copies the command that
/// runs them in the person's folder.
fn baseline_row(conn: &Connection, repo: &str, since: f64) -> Result<TodoItem, StoreError> {
    let folder = work::get_repo(conn, repo)?.map(|r| r.source_path);
    let tests = runtime::full_test(conn, repo).ok().flatten();
    let run = folder.zip(tests).map(|(cwd, t)| copy_command(t.argv, &cwd));
    Ok(row(
        item_id(TodoKind::BaselineBlocked, repo),
        TodoKind::BaselineBlocked,
        Level::High,
        TargetRef::new(Kind::Repo, repo).ok(),
        message(MessageKey::TodoBaselineBlockedTitle, &[], Vec::new()),
        since,
        run.into_iter().collect(),
    ))
}

/// Some build has no judge of another model left (§8.4 decision 3), because a person stopped
/// or switched it off or a fault did. A limit, a rest and a missing login pass by themselves
/// or have their own row.
fn judge_row(conn: &Connection, off: &[Off]) -> Result<Option<TodoItem>, StoreError> {
    let stops = read::active_stops(conn)?;
    if off.is_empty() && stops.is_empty() {
        return Ok(None);
    }
    let gone_since = |o: &Offering| {
        let off = off
            .iter()
            .find(|r| r.id == o.id && !waits_for_login(&r.reason))
            .map(|r| r.since);
        off.or_else(|| {
            let stop = stops.iter().find(|s| match s.scope.as_str() {
                "offering" => s.target.as_deref() == Some(&o.id),
                "vendor" => s.target.as_deref() == Some(&o.model_vendor),
                _ => false,
            });
            stop.map(|s| s.created_at)
        })
    };
    let Some((workers, judges)) = stall::build_routes(conn) else {
        return Ok(None);
    };
    let (gone, left): (Vec<_>, Vec<_>) = judges.into_iter().partition(|v| gone_since(v).is_some());
    let alone: Vec<_> = workers
        .iter()
        .filter(|w| gone_since(w).is_none() && lacks_cross_verifier(w, &left))
        .collect();
    let wanted: Vec<_> = gone
        .iter()
        .filter(|v| alone.iter().any(|w| !same_model(&w.model, &v.model)))
        .collect();
    let Some(since) = wanted.iter().filter_map(|v| gone_since(v)).reduce(f64::max) else {
        return Ok(None);
    };
    let routes: Vec<&str> = off
        .iter()
        .filter(|r| !r.leaked && wanted.iter().any(|v| v.id == r.id))
        .map(|r| r.id.as_str())
        .collect();
    let mut actions = Vec::new();
    if !routes.is_empty() {
        actions.push(turn_on(&routes));
    }
    Ok(Some(row(
        item_id(TodoKind::NoCrossVerifier, "all"),
        TodoKind::NoCrossVerifier,
        Level::Warn,
        None,
        message(MessageKey::TodoNoCrossVerifierTitle, &[], Vec::new()),
        since,
        actions,
    )))
}

/// A title that names the CLI.
pub(super) fn about_cli(title: MessageKey, harness: &str) -> MessageRef {
    let harness = Scalar::Str(harness.to_owned());
    message(title, &[("harness", harness)], Vec::new())
}

/// Nothing runs on this CLI since it did something unexpected (§5) or its vendor turned the
/// version away (§4.7). Another version of it brings its routes back. The person can turn one on
/// before that, but not to run a version that is refused again.
fn stopped_row(harness: &str, cli: &Stopped<'_>) -> TodoItem {
    let act = match cli.outdated {
        Some(_) => open_screen("detect", MessageKey::ViewDetect),
        None => turn_on(&cli.routes),
    };
    let mut item = row(
        item_id(TodoKind::CliStopped, harness),
        TodoKind::CliStopped,
        Level::High,
        None,
        about_cli(MessageKey::TodoCliStoppedCliTitle, harness),
        cli.since,
        vec![act],
    );
    item.detail = cli.outdated.map(|why| shown(why, TextOrigin::Engine));
    item
}

/// `Enter` opens the CLI's own login (§6.3); a person who logged in elsewhere has it asked again.
fn login_row(harness: &str, since: f64) -> TodoItem {
    let (kind, title) = if harness == "agy" {
        let title = message(MessageKey::TodoAgyLoginTitle, &[], Vec::new());
        (TodoKind::AgyLogin, title)
    } else {
        let title = about_cli(MessageKey::TodoCredentialMissingCliTitle, harness);
        (TodoKind::CredentialMissing, title)
    };
    row(
        item_id(kind, harness),
        kind,
        Level::High,
        None,
        title,
        since,
        vec![connect(harness), recheck(harness)],
    )
}

/// Log in, or store a value again, at the person's own terminal (§26.13).
pub(super) fn connect(harness: &str) -> ActionSpec {
    let mut spec = action(
        ActionKind::CredConnect,
        MessageKey::ActionCredConnectLabel,
        ConfirmNeed::None,
    );
    spec.params = vec![choice(
        "harness",
        &[harness],
        MessageKey::ValueConnect,
        "harness",
    )];
    spec
}

fn recheck(harness: &str) -> ActionSpec {
    let mut spec = action(
        ActionKind::CliRecheck,
        MessageKey::ActionCliRecheckLabel,
        ConfirmNeed::None,
    );
    spec.key = "r".to_owned();
    spec.params = vec![choice(
        "harness",
        &[harness],
        MessageKey::ValueConnect,
        "harness",
    )];
    spec
}

fn turn_on(routes: &[&str]) -> ActionSpec {
    let mut spec = action(
        ActionKind::OfferingEnable,
        MessageKey::ActionOfferingEnableLabel,
        ConfirmNeed::Enter,
    );
    spec.params = vec![choice(
        "offering_id",
        routes,
        MessageKey::ValueOffering,
        "offering_id",
    )];
    spec
}

/// The parameter `name`, one of `values`, each labelled by `label` with the value as `arg`.
fn choice(name: &str, values: &[&str], label: MessageKey, arg: &str) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        r#type: "choice".to_owned(),
        required: true,
        max_len: None,
        choices: values
            .iter()
            .map(|value| ChoiceOption {
                value: (*value).to_owned(),
                label: PlainMessageRef {
                    key: label,
                    args: BTreeMap::from([(arg.to_owned(), Scalar::Str((*value).to_owned()))]),
                },
            })
            .collect(),
    }
}
