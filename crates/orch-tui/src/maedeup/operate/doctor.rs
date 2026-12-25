//! The report that orch made when it started: what is wrong with this computer and how to put it
//! right (DESIGN.md §22.4, §27.10). `orch doctor` checks again, but only prints what it finds
//! while orch runs. This page only reads.
use super::{
    T,
    draw::{Sheet, list},
    estimate,
    finish::heading,
    over::Side,
    page::{Lines, Look},
    summaries::ago,
};
use crate::maedeup::{
    mapping::{notice, plain},
    theme::*,
};
use orch_contract::{CliDetect, DoctorReport, Level, Locale, LoginState, SkillState};
use ratatui::{style::Color, text::Line};
use serde_json::json;

pub(super) fn look() -> Look {
    Look::Query("doctor", json!({}))
}

/// One CLI in a line: its version, its login and what keeps orch from starting it.
pub(super) fn cli(l: Locale, c: &CliDetect) -> (String, Color) {
    let mut parts = vec![plain(&c.harness)];
    let Some(version) = &c.version else {
        parts.push(T::CliMissing.text(l).into());
        return (parts.join(" · "), GOLD);
    };
    parts[0] = format!("{} {}", parts[0], plain(version));
    let (login, mut color) = match c.login {
        LoginState::Ok => (T::LoginOk, TEXT),
        LoginState::NotNeeded => (T::LoginNotNeeded, TEXT),
        LoginState::Missing => (T::LoginMissing, RED),
        _ => (T::LoginUnknown, GOLD),
    };
    parts.push(login.text(l).into());
    if c.credential == "expiring" {
        parts.push(T::LoginExpiring.text(l).into());
    }
    if c.adapter == "detect_only" {
        parts.push(T::CliDetectOnly.text(l).into());
    } else if !c.tested {
        parts.push(T::CliUntested.text(l).into());
    }
    if parts.len() > 2 && color == TEXT {
        color = GOLD;
    }
    (parts.join(" · "), color)
}

pub(super) fn sheet(v: &Side) -> Sheet {
    let l = v.l;
    let mut lines = Lines::new();
    let report = v
        .json()
        .and_then(|reply| serde_json::from_value::<DoctorReport>(reply.clone()).ok());
    match &report {
        None => lines.push(v.pending(T::DoctorNone)),
        Some(report) => body(l, report, &mut lines),
    }
    Sheet {
        head: T::Doctor.text(l).into(),
        about: report.map_or_else(String::new, |r| {
            format!("{} · {}", ago(l, v.s.at - r.at), T::DoctorWhen.text(l))
        }),
        note: None,
        keys: T::KeysOver,
        lines,
        focus: None,
    }
}

fn body(l: Locale, r: &DoctorReport, out: &mut Lines) {
    let mut say = |text: String, color| out.push(Line::from(span(text, color)));
    if r.findings.is_empty() {
        say(T::DoctorFine.text(l).into(), GEMINI);
    }
    for finding in &r.findings {
        let (mark, color) = match finding.level {
            Level::High => ("✗", RED),
            Level::Warn => ("⚠", GOLD),
            _ => ("·", TEXT),
        };
        say(format!("{mark} {}", notice(l, &finding.message)), color);
        if let Some(fix) = &finding.fix {
            say(format!("    → {}", notice(l, fix)), WHITE);
        }
    }
    heading(l, T::DoctorClis, out);
    for c in &r.clis {
        let (text, color) = cli(l, c);
        out.push(Line::from(span(format!("  {text}"), color)));
    }
    let docker = match (&r.docker.version, r.docker.installed, r.docker.running) {
        (Some(version), _, true) => plain(version),
        (None, _, true) => T::DockerOn.text(l).into(),
        (_, true, false) => T::DockerStopped.text(l).into(),
        _ => T::CliMissing.text(l).into(),
    };
    let git = if r.git_ok { T::GitOk } else { T::GitMissing };
    let tools = format!("  Git {} · Docker {docker}", git.text(l));
    out.push(Line::from(span(tools, TEXT)));
    heading(l, T::LimitLine, out);
    let limits = format!("  {}", estimate::limits(l, &r.limits));
    out.push(Line::from(span(limits, TEXT)));
    heading(l, T::Skills, out);
    let count = |state| r.skills.iter().filter(|s| s.state == state).count();
    let counts = [
        (T::SkillConfirmed, count(SkillState::Confirmed)),
        (T::SkillPending, count(SkillState::Pending)),
        (T::SkillChanged, count(SkillState::Changed)),
        (T::SkillOff, count(SkillState::Disabled)),
    ];
    let counts = counts.map(|(name, n)| format!("{} {n}", name.text(l)));
    out.push(Line::from(span(format!("  {}", counts.join(" · ")), TEXT)));
    if !r.idle_rules.is_empty() {
        heading(l, T::IdleRules, out);
        let rules = list(r.idle_rules.iter().cloned(), "");
        out.push(Line::from(span(format!("  {rules}"), TEXT)));
    }
}
