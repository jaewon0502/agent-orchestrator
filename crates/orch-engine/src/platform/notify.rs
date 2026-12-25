//! Notices that reach the person outside the screen (DESIGN.md §11.3): a macOS or Linux
//! desktop notification and a webhook, both off until the person turns them on.
//!
//! Each fact is told once. Where the event log was read to and which rows were told of are
//! kept in the database before anything is sent, so a manager that ends in between says less
//! rather than the same thing twice. A notice holds a message of the catalog with ids of the
//! engine only: no card title, no worker text and no secret.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use orch_contract::{
    Level, Locale, MessageKey, MessageRef, Notification, Notifier, Scalar, SecretStore, TodoItem,
    TodoKind, Urgency,
};
use orch_store::{Connection, StoreError, read, write};
use serde_json::{Value, json};

use super::Commands;
use super::daemon::Services;
use super::secrets::Secrets;
use crate::policy::schema::AlertsPolicy;

/// Gives the text of a message in a language. The catalog belongs to the screen's crate.
pub type Render = dyn Fn(&MessageRef, Locale) -> String + Send + Sync;

const STATE: &str = "alerts:state";
/// Events read in one look. The next one goes on after them.
const EVENTS: u32 = 200;
/// Notices sent in one look. The rest is on the screen.
const AT_ONCE: usize = 5;
const TOOL: Duration = Duration::from_secs(15);
const HOUR: f64 = 3600.0;
/// An hour's paid spending this many times the mean of the six before it is a spike (§11.3).
const SPIKE: f64 = 3.0;
/// Dollars in an hour under which no spending is called a spike.
const SPIKE_FLOOR: f64 = 1.0;

fn message(key: MessageKey, args: &[(&str, &str)]) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), Scalar::Str((*v).to_owned())))
            .collect(),
        text_args: std::collections::BTreeMap::new(),
    }
}

/// Whether the person is told of `row` when it comes: it waits for a decision, no account has any
/// limit left for the work, or bought credits are spent (§11.3).
fn matters(row: &TodoItem) -> bool {
    row.urgency == Urgency::DecideNow
        || matches!(row.kind, TodoKind::LimitsExhausted | TodoKind::PaidCredits)
}

/// What the person is not told of yet: `rows` that matter, then events, then a spending spike.
/// The first look only remembers what is there.
///
/// # Errors
/// A database failure.
pub fn due(
    conn: &mut Connection,
    policy: &AlertsPolicy,
    rows: &[TodoItem],
    now: f64,
) -> Result<Vec<Notification>, StoreError> {
    let last = newest(conn)?;
    let rows: Vec<&TodoItem> = rows.iter().filter(|r| matters(r)).collect();
    let ids: BTreeSet<&str> = rows.iter().map(|r| r.item_id.as_str()).collect();
    let old = read::kv_get(conn, STATE)?.filter(Value::is_object);
    let mut told = Vec::new();
    let mut read_to = last;
    let mut spiked = old.as_ref().and_then(|s| s["spiked_at"].as_f64());
    if let Some(old) = &old {
        let known: BTreeSet<&str> = old["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        told.extend(
            rows.iter()
                .filter(|r| !known.contains(r.item_id.as_str()))
                .map(|r| row_notice(r)),
        );
        let since = old["event"].as_i64().unwrap_or(last);
        if since < last {
            let since = (since > 0).then(|| format!("E{since}"));
            let events = read::list_events(conn, since.as_deref(), None, EVENTS)?;
            for e in &events {
                read_to = e.n;
                told.extend(event_notice(conn, policy, e)?);
            }
        }
        if spiked.is_none_or(|at| now - at >= HOUR) && spike(conn, now)? {
            spiked = Some(now);
            told.push(Notification {
                title: message(MessageKey::NotifySpendSpike, &[]),
                item_id: String::new(),
                level: Level::Warn,
            });
        }
    }
    let next = json!({"event": read_to, "rows": ids, "spiked_at": spiked});
    if old.as_ref() != Some(&next) {
        write(conn, |tx| orch_store::write::kv_set(tx, STATE, &next, now))?;
    }
    told.sort_by_key(|n| match n.level {
        Level::High => 0,
        Level::Warn => 1,
        _ => 2,
    });
    told.truncate(AT_ONCE);
    Ok(told)
}

/// Forget what was told: once notices are on again, only what is new then is told.
///
/// # Errors
/// A database failure.
pub fn forget(conn: &mut Connection, now: f64) -> Result<(), StoreError> {
    if read::kv_get(conn, STATE)?.is_none_or(|v| v.is_null()) {
        return Ok(());
    }
    write(conn, |tx| {
        orch_store::write::kv_set(tx, STATE, &Value::Null, now)
    })
}

/// Whether the person turned any notice on.
#[must_use]
pub fn wanted(policy: &AlertsPolicy) -> bool {
    policy.desktop || !policy.webhook_url_keychain_ref.is_empty()
}

fn newest(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row("SELECT COALESCE(MAX(n), 0) FROM events", [], |r| r.get(0))?)
}

/// A row's own title when it holds engine values alone. One with a card's or a person's words
/// is told by its id only.
fn row_notice(row: &TodoItem) -> Notification {
    let title = match (&row.target, row.kind) {
        (Some(target), TodoKind::Unhold) => {
            message(MessageKey::NotifyUnhold, &[("card", &target.id)])
        }
        _ if row.title.text_args.is_empty() => row.title.clone(),
        _ => message(MessageKey::NotifyOpenOrch, &[("item_id", &row.item_id)]),
    };
    Notification {
        title,
        item_id: row.item_id.clone(),
        level: row.level,
    }
}

/// The events that no row tells of. A login that is lost is a row (`agy_login`), and an event
/// for each route it turns off.
fn event_notice(
    conn: &Connection,
    policy: &AlertsPolicy,
    e: &read::EventRow,
) -> Result<Option<Notification>, StoreError> {
    let subject = |key: &str| e.subject_ids[key].as_str().unwrap_or("");
    // `SELECT (…)` gives one row, NULL when nothing is found.
    let one = |sql: &str, id: &str| -> Result<Option<String>, StoreError> {
        Ok(conn.query_row(&format!("SELECT ({sql})"), [id], |r| r.get(0))?)
    };
    let card = subject("card");
    let (key, arg, level) = match e.kind.as_str() {
        "goal_state" if policy.notify_on_goal_complete && e.payload["state"] == "done" => {
            // A goal of Screen 0 still runs after its last merge: it is complete with the event
            // that says that its `briefing` was made.
            let briefed = "SELECT goal_id FROM phase0_sessions WHERE goal_id = ?1";
            let complete = match one(briefed, subject("goal"))? {
                Some(_) => e.payload["briefing"] == true,
                None => e.payload["briefing"].is_null(),
            };
            if !complete {
                return Ok(None);
            }
            (
                MessageKey::NotifyGoalDone,
                ("goal_id", subject("goal")),
                Level::Info,
            )
        }
        "merged" => {
            let judged = one(
                "SELECT diversity FROM verdicts WHERE card_id = ?1 AND verdict = 'PASS' \
                 ORDER BY rowid DESC LIMIT 1",
                card,
            )?;
            if judged.is_none_or(|d| d == "cross_vendor") {
                return Ok(None);
            }
            (
                MessageKey::NotifyLowDiversityMerge,
                ("card_id", card),
                Level::Info,
            )
        }
        "card_cost" => (MessageKey::NotifyCardCost, ("card_id", card), Level::Warn),
        // A rest after infrastructure failures: the other ways a route goes off are rows.
        "offering_disabled" if e.payload["until"].is_number() => {
            return Ok(Some(Notification {
                title: message(MessageKey::NotifyInfraBreaker, &[]),
                item_id: String::new(),
                level: Level::Warn,
            }));
        }
        "attempt_finished" if e.payload["outcome"] == "policy_block" => (
            MessageKey::NotifyContentBlock,
            ("card_id", card),
            Level::Warn,
        ),
        "attempt_finished" => {
            let why = one(
                "SELECT reason FROM attempts WHERE id = ?1",
                subject("attempt"),
            )?;
            if !why.is_some_and(|w| w.starts_with(crate::manager::turn::RUNAWAY)) {
                return Ok(None);
            }
            return Ok(Some(Notification {
                title: message(MessageKey::NotifyRunawayStop, &[]),
                item_id: String::new(),
                level: Level::Warn,
            }));
        }
        _ => return Ok(None),
    };
    Ok(Some(Notification {
        title: message(key, &[arg]),
        item_id: String::new(),
        level,
    }))
}

/// Whether the last hour cost far more than the six before it, in money paid beyond a
/// subscription.
fn spike(conn: &Connection, now: f64) -> Result<bool, StoreError> {
    let spent = |from: f64, to: f64| -> Result<f64, StoreError> {
        Ok(conn.query_row(
            "SELECT COALESCE(SUM(usd_est), 0.0) FROM ledger \
             WHERE paid = 1 AND ts > ?1 AND ts <= ?2",
            [from, to],
            |r| r.get(0),
        )?)
    };
    let hour = spent(now - HOUR, now)?;
    Ok(hour >= SPIKE_FLOOR && hour > SPIKE * spent(now - 7.0 * HOUR, now - HOUR)? / 6.0)
}

/// The desktop's own notifications: `osascript` on macOS, `notify-send` on Linux.
pub struct Desktop {
    pub services: Services,
    pub commands: Arc<dyn Commands>,
    pub render: Arc<Render>,
    pub locale: Locale,
}

/// A POST of the text to an address the person keeps in the secret store.
pub struct Webhook {
    pub commands: Arc<dyn Commands>,
    pub secrets: Secrets,
    /// The name the address is kept under.
    pub account: String,
    pub render: Arc<Render>,
    pub locale: Locale,
}

/// The title and, for a row, where to find it. Control characters are taken out (§11.3).
fn texts(n: &Notification, render: &Render, locale: Locale) -> [String; 2] {
    let clean = |m: &MessageRef| -> String {
        render(m, locale)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    };
    let body = if n.item_id.is_empty() || n.title.key == MessageKey::NotifyOpenOrch {
        String::new()
    } else {
        clean(&message(
            MessageKey::NotifyOpenOrch,
            &[("item_id", &n.item_id)],
        ))
    };
    [clean(&n.title), body]
}

impl Notifier for Desktop {
    fn kind(&self) -> &str {
        match self.services {
            Services::Launchd => "macos",
            Services::Systemd => "notify_send",
        }
    }

    fn send(&mut self, n: &Notification) -> bool {
        let [title, body] = texts(n, &*self.render, self.locale);
        let argv: &[&str] = match self.services {
            // The texts are arguments and never part of the script. The first argument is
            // fixed, so no text is taken for an option.
            Services::Launchd => &[
                "/usr/bin/osascript",
                "-e",
                "on run argv",
                "-e",
                "display notification (item 3 of argv) with title (item 1 of argv) subtitle (item 2 of argv)",
                "-e",
                "end run",
                "orch",
                &title,
                &body,
            ],
            Services::Systemd => &["notify-send", "--app-name=orch", "--", &title, &body],
        };
        self.commands.run(argv, "", TOOL).ok
    }
}

/// What a webhook's service wants in the body. `None` for an address that is not a plain
/// `https` one.
fn service(address: &str) -> Option<&'static str> {
    let rest = address.strip_prefix("https://")?;
    if address
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\')
    {
        return None;
    }
    let host = rest.split(['/', '?', '#', ':']).next()?;
    Some(match host {
        "" => return None,
        "hooks.slack.com" => "slack",
        "discord.com" | "discordapp.com" => "discord",
        "api.telegram.org" => "telegram",
        _ if host.starts_with("ntfy.") => "ntfy",
        _ => "webhook",
    })
}

impl Webhook {
    /// The service behind the kept address, `None` when there is no usable one.
    #[must_use]
    pub fn channel(&self) -> Option<&'static str> {
        service(&self.secrets.read(&self.account).ok()?)
    }
}

impl Notifier for Webhook {
    fn kind(&self) -> &str {
        "webhook"
    }

    /// The address is a secret too: it goes to `curl` on its input and not as an argument that
    /// other programs can read.
    fn send(&mut self, n: &Notification) -> bool {
        let Ok(address) = self.secrets.read(&self.account) else {
            return false;
        };
        crate::redact::register([address.as_str()]);
        let Some(service) = service(&address) else {
            return false;
        };
        let [title, body] = texts(n, &*self.render, self.locale);
        let text = if body.is_empty() {
            title
        } else {
            format!("{title}\n{body}")
        };
        let (kind, data) = match service {
            "ntfy" => ("text/plain; charset=utf-8", text),
            "slack" | "telegram" => ("application/json", json!({"text": text}).to_string()),
            "discord" => ("application/json", json!({"content": text}).to_string()),
            _ => (
                "application/json",
                json!({"text": text, "item_id": n.item_id, "level": n.level}).to_string(),
            ),
        };
        let quote = |s: &str| {
            let s = s.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{}\"", s.replace('\n', "\\n"))
        };
        let config = format!(
            "url = {}\nheader = \"Content-Type: {kind}\"\ndata-raw = {}\n",
            quote(&address),
            quote(&data)
        );
        let argv = [
            "/usr/bin/curl",
            // First: the person's own settings could follow a redirect or write the address down.
            "--disable",
            "--silent",
            "--fail",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--max-time",
            "5",
            "--proto",
            "=https",
            "--config",
            "-",
        ];
        let ran = self.commands.run(&argv, &config, TOOL);
        // A redirect is no failure to curl, but nothing arrived.
        ran.ok && ran.text.trim().starts_with('2')
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Recorded, ok};
    use super::*;
    use crate::state::StatePaths;
    use orch_contract::SecretsBackend;

    const NOW: f64 = 1_000_000.0;

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        conn
    }

    fn emit(conn: &mut Connection, kind: &str, subject: (&str, &str), payload: Value) {
        write(conn, |tx| {
            crate::events::emit(
                tx,
                kind,
                crate::events::Level::Info,
                &std::collections::BTreeMap::from([(subject.0.to_owned(), subject.1.to_owned())]),
                payload.as_object().unwrap(),
                NOW,
            )
            .map_err(|_| StoreError::Invalid("event"))
        })
        .unwrap();
    }

    fn row(id: &str, title: MessageRef) -> TodoItem {
        TodoItem {
            item_id: id.to_owned(),
            version: 1,
            kind: TodoKind::ResumeAll,
            urgency: orch_contract::Urgency::DecideNow,
            level: Level::High,
            target: None,
            title,
            detail: None,
            created_at: NOW,
            actions: Vec::new(),
            premise_report: None,
            one_way: Vec::new(),
            package: None,
            proof: None,
            control_apply: None,
            covers: None,
            repo_changes: None,
            route_off: None,
            violations: None,
        }
    }

    fn keys(told: &[Notification]) -> Vec<MessageKey> {
        told.iter().map(|n| n.title.key).collect()
    }

    #[test]
    fn a_row_and_a_finished_goal_are_told_once() {
        let mut conn = db();
        let policy = AlertsPolicy::default();
        emit(
            &mut conn,
            "goal_state",
            ("goal", "G00001"),
            json!({"state": "done"}),
        );
        let first = row("a:1", message(MessageKey::TodoResumeAllTitle, &[]));
        // What was there before notices existed is not told of afterwards.
        assert!(
            due(&mut conn, &policy, std::slice::from_ref(&first), NOW)
                .unwrap()
                .is_empty()
        );

        let mut worded = message(MessageKey::TodoUnholdTitle, &[]);
        worded.text_args.insert(
            "title".to_owned(),
            orch_contract::DisplayText {
                text: "words of a worker".to_owned(),
                origin: orch_contract::TextOrigin::Worker,
                truncated: false,
                tainted: false,
            },
        );
        let rows = [first, row("b:2", worded)];
        emit(
            &mut conn,
            "goal_state",
            ("goal", "G00002"),
            json!({"state": "active"}),
        );
        emit(
            &mut conn,
            "goal_state",
            ("goal", "G00002"),
            json!({"state": "done"}),
        );
        let told = due(&mut conn, &policy, &rows, NOW).unwrap();
        assert_eq!(
            keys(&told),
            [MessageKey::NotifyOpenOrch, MessageKey::NotifyGoalDone]
        );
        assert_eq!(told[0].item_id, "b:2");
        assert!(told.iter().all(|n| n.title.text_args.is_empty()));
        assert!(due(&mut conn, &policy, &rows, NOW).unwrap().is_empty());

        // A row that went and came back waits again.
        due(&mut conn, &policy, &rows[..1], NOW).unwrap();
        assert_eq!(due(&mut conn, &policy, &rows, NOW).unwrap().len(), 1);

        let quiet = AlertsPolicy {
            notify_on_goal_complete: false,
            ..policy.clone()
        };
        emit(
            &mut conn,
            "goal_state",
            ("goal", "G00003"),
            json!({"state": "done"}),
        );
        assert!(due(&mut conn, &quiet, &rows, NOW).unwrap().is_empty());

        // Turned off and on again: what came meanwhile stays on the screen alone.
        forget(&mut conn, NOW).unwrap();
        emit(
            &mut conn,
            "goal_state",
            ("goal", "G00004"),
            json!({"state": "done"}),
        );
        assert!(due(&mut conn, &policy, &[], NOW).unwrap().is_empty());
    }

    /// The last merge does not end a goal of Screen 0: its last proofs run after it, and a repair
    /// merges once more.
    #[test]
    fn a_goal_of_screen_0_is_told_as_complete_with_its_briefing() {
        let mut conn = db();
        conn.execute_batch(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                 VALUES ('R1', '/tmp/r', '/tmp/r', 'main', 1);
             INSERT INTO goals (id, repo_id, prompt, state, phase, allowed_effects, created_at,
                     updated_at)
                 VALUES ('G1', 'R1', 'demo', 'done', 'running', '[]', 1, 1);
             INSERT INTO phase0_sessions (goal_id, folder_json, updated_at)
                 VALUES ('G1', '{}', 1);",
        )
        .unwrap();
        let policy = AlertsPolicy::default();
        due(&mut conn, &policy, &[], NOW).unwrap();
        for (payload, told) in [
            (json!({"state": "done", "cards": 11}), 0),
            (json!({"state": "done", "cards": 13}), 0),
            (json!({"state": "done", "briefing": false}), 0),
            (json!({"state": "done", "briefing": true}), 1),
        ] {
            emit(&mut conn, "goal_state", ("goal", "G1"), payload);
            let notices = due(&mut conn, &policy, &[], NOW).unwrap();
            assert_eq!(keys(&notices), vec![MessageKey::NotifyGoalDone; told]);
        }
    }

    #[test]
    fn of_the_rows_without_a_decision_only_limits_and_paid_credits_are_told() {
        let mut conn = db();
        let policy = AlertsPolicy::default();
        due(&mut conn, &policy, &[], NOW).unwrap();
        let fyi = |id: &str, kind, title| TodoItem {
            kind,
            urgency: Urgency::Fyi,
            ..row(id, message(title, &[]))
        };
        let limits = MessageKey::TodoLimitsExhaustedUnknownTitle;
        let paid = MessageKey::TodoPaidCreditsTitle;
        let rows = [
            fyi("limits_exhausted:all", TodoKind::LimitsExhausted, limits),
            fyi("paid_credits:claude", TodoKind::PaidCredits, paid),
            fyi(
                "landing_pending:G1",
                TodoKind::LandingPending,
                MessageKey::TodoLandingPendingTitle,
            ),
        ];
        let told = due(&mut conn, &policy, &rows, NOW).unwrap();
        assert_eq!(keys(&told), [limits, paid]);
        assert!(due(&mut conn, &policy, &rows, NOW).unwrap().is_empty());
    }

    #[test]
    fn a_route_that_rests_after_infra_failures_is_told() {
        let mut conn = db();
        let policy = AlertsPolicy::default();
        due(&mut conn, &policy, &[], NOW).unwrap();
        let why = json!({"reason": "infrastructure failures on several cards", "until": NOW + 9.0});
        emit(&mut conn, "offering_disabled", ("offering", "a1"), why);
        let told = due(&mut conn, &policy, &[], NOW).unwrap();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].title.key, MessageKey::NotifyInfraBreaker);
    }

    #[test]
    fn a_card_that_costs_far_too_much_is_told() {
        let mut conn = db();
        let policy = AlertsPolicy::default();
        due(&mut conn, &policy, &[], NOW).unwrap();
        emit(&mut conn, "card_cost", ("card", "C00001"), json!({}));
        let told = due(&mut conn, &policy, &[], NOW).unwrap();
        let title = message(MessageKey::NotifyCardCost, &[("card_id", "C00001")]);
        assert_eq!(told.iter().map(|n| &n.title).collect::<Vec<_>>(), [&title]);
    }

    /// The login belongs to the CLI, and each of its routes that runs into it is turned off by
    /// an event of its own.
    #[test]
    fn a_lost_login_is_told_once_however_many_routes_it_turns_off() {
        let mut conn = db();
        let policy = AlertsPolicy::default();
        due(&mut conn, &policy, &[], NOW).unwrap();
        for id in ["a1", "a2"] {
            conn.execute(
                "INSERT INTO offerings (id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, updated_at) VALUES (?1, 'agy', 'r', ?1, 'm', 'v', 'o', 0)",
                [id],
            )
            .unwrap();
            let why = json!({"reason": crate::hold_actions::LOGIN_REASON});
            emit(&mut conn, "offering_disabled", ("offering", id), why);
        }
        let rows = [row(
            "agy_login:agy",
            message(MessageKey::TodoAgyLoginTitle, &[]),
        )];
        let told = due(&mut conn, &policy, &rows, NOW).unwrap();
        assert_eq!(keys(&told), [MessageKey::TodoAgyLoginTitle]);
    }

    #[test]
    fn paid_spending_far_over_the_last_hours_is_told_once_an_hour() {
        let mut conn = db();
        let policy = AlertsPolicy::default();
        let spend = |conn: &Connection, ago: f64, usd: f64, paid: i64| {
            conn.execute(
                "INSERT INTO ledger (ts, offering_id, usd_est, paid) VALUES (?1, 'o', ?2, ?3)",
                (NOW - ago, usd, paid),
            )
            .unwrap();
        };
        due(&mut conn, &policy, &[], NOW).unwrap();
        spend(&conn, 2.0 * HOUR, 6.0, 1);
        spend(&conn, 60.0, 2.9, 1);
        // An estimate inside a subscription costs nobody money.
        spend(&conn, 60.0, 500.0, 0);
        assert!(due(&mut conn, &policy, &[], NOW).unwrap().is_empty());
        spend(&conn, 60.0, 0.2, 1);
        assert_eq!(
            keys(&due(&mut conn, &policy, &[], NOW).unwrap()),
            [MessageKey::NotifySpendSpike]
        );
        assert!(due(&mut conn, &policy, &[], NOW + 60.0).unwrap().is_empty());
    }

    fn render() -> Arc<Render> {
        Arc::new(|m, _| format!("{} \"{:?}\"\u{7}", m.key.as_str(), m.args.values().next()))
    }

    #[test]
    fn the_texts_are_arguments_and_the_address_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let address = "https://hooks.example/T0/private-part";
        let tools = Arc::new(Recorded::new(move |argv| {
            if argv.contains(&"find-generic-password") {
                ok(address)
            } else {
                ok("200")
            }
        }));
        let n = Notification {
            title: message(MessageKey::NotifyUnhold, &[("card", "C00001")]),
            item_id: "unhold:C00001".to_owned(),
            level: Level::High,
        };
        let mut desktop = Desktop {
            services: Services::Launchd,
            commands: tools.clone(),
            render: render(),
            locale: Locale::En,
        };
        assert!(desktop.send(&n));
        let mut hook = Webhook {
            commands: tools.clone(),
            secrets: Secrets::with_backend(
                SecretsBackend::Keychain,
                &StatePaths::new(dir.path()),
                tools.clone(),
            ),
            account: "webhook".to_owned(),
            render: render(),
            locale: Locale::En,
        };
        assert!(hook.send(&n));
        let calls = tools.calls.lock().unwrap();
        let (argv, _) = &calls[0];
        let script: Vec<&String> = argv.iter().skip(1).step_by(2).take(3).collect();
        assert_eq!(script, ["-e", "-e", "-e"]);
        assert!(argv[2..7].iter().all(|a| !a.contains("C00001")));
        assert_eq!(argv[7], "orch");
        assert!(argv[8].contains("C00001") && argv[9].contains("unhold:C00001"));
        assert!(!argv.iter().any(|a| a.contains('\u{7}')));
        assert!(crate::redact::current().has_registered(address));
        let (argv, input) = calls.last().unwrap();
        assert_eq!(argv[1], "--disable");
        assert!(!argv.iter().any(|a| a.contains("private-part")));
        assert!(input.contains(address) && input.contains("\\\"level\\\":\\\"high\\\""));
        assert_eq!(input.lines().count(), 3, "{input}");
    }

    #[test]
    fn the_body_is_what_the_service_takes() {
        for (address, want) in [
            ("https://hooks.slack.com/services/x", Some("slack")),
            ("https://discord.com/api/webhooks/1/x", Some("discord")),
            (
                "https://api.telegram.org/bot1:x/sendMessage?chat_id=2",
                Some("telegram"),
            ),
            ("https://ntfy.sh/topic", Some("ntfy")),
            ("https://example.test:8443/x", Some("webhook")),
            ("http://ntfy.sh/topic", None),
            ("https://example.test/\"\noutput = /etc/x", None),
            ("https:///x", None),
        ] {
            assert_eq!(service(address), want, "{address}");
        }
    }
}
