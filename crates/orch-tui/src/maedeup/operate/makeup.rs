//! `w`: who works now, on which route and with which model (DESIGN.md §26.12). It only shows.
use super::{T, draw::Sheet, over::Side, page::Lines, peek::model};
use crate::maedeup::{
    facts::{commander, run_mode, share},
    mapping::{duration, notice, plain, playbook},
    theme::*,
};
use orch_contract::{CommanderState, LeaseState, Locale, RoleRouteView};
use ratatui::text::Line;

fn fact(title: &str, text: String) -> Line<'static> {
    Line::from(vec![span(format!("{title}  "), GOLD), span(text, TEXT)])
}

pub(super) fn role_name(l: Locale, role: &str) -> String {
    match role {
        "plan" => T::RolePlan.text(l).to_owned(),
        "test" => T::RoleTest.text(l).into(),
        "build" => T::RoleBuild.text(l).into(),
        "verify" => T::RoleVerify.text(l).into(),
        "chore" => T::RoleChore.text(l).into(),
        other => plain(other),
    }
}

fn role(l: Locale, r: &RoleRouteView, out: &mut Lines) {
    let name = role_name(l, &r.role);
    let order: Vec<String> = r.order.iter().map(|id| plain(id)).collect();
    let running = r.running_attempts.to_string();
    let running = T::MakeupRunning.fill(l, &[("n", &running)]);
    out.push(Line::default());
    out.push(fact(&name, format!("{} · {running}", order.join(" → "))));
    // The routes a role can use now stand in its order, each with its model.
    for (n, id) in r.active.iter().enumerate() {
        let mut text = format!("  {}", plain(id));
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
                plain(&skip.offering_id),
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
