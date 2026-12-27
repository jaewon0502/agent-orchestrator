//! `w`: who works now, on which route and with which model (DESIGN.md §26.12). It only shows.
use super::{T, draw::Sheet, over::Side, page::Lines, peek::model};
use crate::maedeup::{
    facts::{commander, run_mode, share},
    mapping::{duration, notice, plain, playbook, route},
    theme::*,
};
use orch_contract::{CommanderState, LeaseState, Locale, RoleRouteView, StallCode};
use ratatui::text::Line;

fn fact(title: &str, text: String) -> Line<'static> {
    Line::from(vec![span(format!("{title}  "), GOLD), span(text, TEXT)])
}

fn role(l: Locale, r: &RoleRouteView, out: &mut Lines) {
    let name = match r.role.as_str() {
        "plan" => T::RolePlan.text(l).to_owned(),
        "test" => T::RoleTest.text(l).into(),
        "build" => T::RoleBuild.text(l).into(),
        "verify" => T::RoleVerify.text(l).into(),
        "chore" => T::FirstChore.text(l).into(),
        other => plain(other),
    };
    let skipped = r.skipped.iter().map(|skip| &skip.offering_id);
    let all: Vec<_> = r.order.iter().chain(skipped).map(|id| &**id).collect();
    let route = |id: &str| route(l, id, &all);
    let order: Vec<String> = r.order.iter().map(|id| route(id)).collect();
    let running = r.running_attempts.to_string();
    let running = T::MakeupRunning.fill(l, &[("n", &running)]);
    out.push(Line::default());
    out.push(fact(&name, format!("{} · {running}", order.join(" → "))));
    // The routes a role can use now stand in its order, each with its model.
    for (n, id) in r.active.iter().enumerate() {
        let mut text = format!("  {}", route(id));
        if let Some(info) = r.models.get(n) {
            text.push_str(&format!(" · {}", model(l, info)));
        }
        if n == 0 {
            text.push_str(&format!(" · {}", T::MakeupPick.text(l)));
        }
        let mismatch = r.models.get(n).is_some_and(|m| m.mismatch);
        let color = match (mismatch, n) {
            (true, _) => GOLD,
            (_, 0) => WHITE,
            _ => TEXT,
        };
        out.push(Line::from(span(text, color)));
    }
    for skip in &r.skipped {
        out.push(Line::from(span(
            format!(
                "  {} {}: {}",
                T::MakeupSkipped.text(l),
                route(&skip.offering_id),
                notice(l, &skip.reason)
            ),
            MUTED,
        )));
    }
}

pub(super) fn sheet(v: &Side) -> Sheet {
    let (l, s) = (v.l, v.s);
    let o = &s.orchestration;
    let version = plain(&o.engine_version);
    let mode = run_mode(l, o.run_mode);
    let mut engine = vec![T::MakeupEngine.fill(l, &[("version", &version), ("mode", &mode)])];
    match s.engine.lease {
        LeaseState::Held => engine.push(T::LeaseHeld.text(l).into()),
        LeaseState::Released => engine.push(T::LeaseReleased.text(l).into()),
        LeaseState::Lost => engine.push(T::LeaseLost.text(l).into()),
        _ => {}
    }
    if let Some(at) = s.engine.started_at {
        engine.push(T::MakeupStarted.fill(l, &[("time", &duration(l, s.at - at))]));
    }
    let mut chief = commander(l, o.commander.state).to_owned();
    if o.commander.state == CommanderState::NotYet {
        chief.push_str(&format!(" · {}", T::CommanderRules.text(l)));
    }
    if let Some(info) = &o.commander.model {
        chief.push_str(&format!(" · {}", model(l, info)));
    }
    let mut lines = vec![
        fact(T::MakeupOrchestrator.text(l), engine.join(" · ")),
        fact(T::MakeupCommander.text(l), chief),
    ];
    let goals: Vec<String> = s
        .goals
        .iter()
        .map(|g| format!("{} {}", plain(&g.goal_id), playbook(l, g.playbook)))
        .collect();
    if !goals.is_empty() {
        lines.push(fact(T::MakeupPlaybooks.text(l), goals.join(" · ")));
    }
    lines.push(fact(
        T::MakeupShareTitle.text(l),
        share(l, T::MakeupShareLong, &o.verify_share),
    ));
    if let Some(width) = o.effective_width {
        let (now, room) = (s.counters.running, width.floor().max(1.0));
        // Few cards can run for other reasons, and then another worker would do nothing.
        let mut why = s.cards.iter().filter_map(|c| c.stall.as_ref());
        let text = if now as f64 >= room {
            T::MakeupWidthFull
        } else if why.any(|w| w.reason == StallCode::WorkerLimit) {
            T::MakeupWidthMore
        } else {
            T::MakeupWidthRoom
        };
        let values = [("now", &*now.to_string()), ("n", &*room.to_string())];
        lines.push(fact(T::MakeupWidth.text(l), text.fill(l, &values)));
    }
    for r in &o.roles {
        role(l, r, &mut lines);
    }
    if o.roles.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(span(T::MakeupNoRoles.text(l), MUTED)));
    }
    Sheet {
        head: T::Makeup.text(l).into(),
        about: T::MakeupWhat.text(l).into(),
        note: None,
        keys: T::KeysMakeup,
        lines,
        focus: None,
    }
}
