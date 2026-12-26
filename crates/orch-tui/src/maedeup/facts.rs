//! The two lines under the head of the home: how this engine runs (DESIGN.md §26.1), and which
//! models work for it (§26.12). The engine decides every value. Nothing is judged again here.
use super::{
    mapping::{duration, model_name, plain, word},
    theme::*,
};
use crate::i18n::ScreenText as T;
use orch_contract::{
    ApprovalMode, CommanderState, EngineState, JudgeDiversity, LimitRow, Locale, MessageKey,
    ModelConfidence, QuotaKnowledge, RunMode, Snapshot, VerifyShare,
};
use ratatui::{style::Color, text::Line};

pub(super) type Badge = (String, Color);

#[derive(Default, Clone, Debug)]
pub(super) struct Facts {
    modes: Vec<Badge>,
    /// Every window of every account, and the fullest window of each account.
    limits: Vec<Badge>,
    tight: Vec<Badge>,
    reserve: Option<Badge>,
    /// The second line. The parts with the highest number are the first to go when it is narrow.
    makeup: Vec<(u8, String)>,
}

impl Facts {
    pub fn new(s: &Snapshot) -> Self {
        let l = s.modes.locale;
        let mut tight: Vec<&LimitRow> = Vec::new();
        for row in &s.limits {
            match tight.iter_mut().find(|r| r.account == row.account) {
                Some(old) if row.used_pct > old.used_pct => *old = row,
                Some(_) => {}
                None => tight.push(row),
            }
        }
        Self {
            modes: modes(s),
            limits: s.limits.iter().map(|r| limit(l, s, r)).collect(),
            tight: tight.into_iter().map(|r| limit(l, s, r)).collect(),
            reserve: reserve(l, s),
            makeup: makeup(l, s),
        }
    }

    /// `logins`: how many CLIs are logged in, and of how many that is not known.
    pub fn badges(&self, l: Locale, width: u16, logins: Option<(usize, usize)>) -> Line<'_> {
        let logins = logins.map(|logins| logged_in(l, logins));
        let line = |limits: &[Badge]| {
            let mut line = Line::default();
            for (text, color) in &self.modes {
                line.push_span(span(format!("[{text}] "), *color));
            }
            let parts = logins.iter().chain(limits).chain(&self.reserve);
            for (n, (text, color)) in parts.enumerate() {
                let gap = if n == 0 { " " } else { " · " };
                line.push_span(span(gap, EDGE));
                line.push_span(span(text.clone(), *color));
            }
            line
        };
        let full = line(&self.limits);
        let mut line = if full.width() <= usize::from(width) {
            full
        } else {
            line(&self.tight)
        };
        // A part goes with the gap before it. The modes have none.
        while line.width() > usize::from(width) && line.spans.len() > 1 {
            let part = if line.spans.len() > self.modes.len() {
                2
            } else {
                1
            };
            line.spans.truncate(line.spans.len() - part);
        }
        line
    }

    pub fn makeup(&self, width: u16) -> String {
        let mut parts: Vec<_> = self.makeup.iter().collect();
        loop {
            let texts: Vec<&str> = parts.iter().map(|(_, text)| text.as_str()).collect();
            let line = texts.join(" · ");
            let last = parts.iter().map(|(n, _)| *n).max().unwrap_or(0);
            if last == 0 || Line::from(line.as_str()).width() <= usize::from(width) {
                return line;
            }
            parts.retain(|(n, _)| *n != last);
        }
    }
}

pub(super) fn logged_in(l: Locale, (n, unknown): (usize, usize)) -> Badge {
    let [n_text, unknown_text] = [n, unknown].map(|n| n.to_string());
    let values = [("n", &*n_text), ("unknown", &unknown_text)];
    let text = if unknown > 0 {
        T::LoggedInUnsure
    } else {
        T::LoggedIn
    };
    (text.fill(l, &values), if n == 0 { GOLD } else { GREEN })
}

fn modes(s: &Snapshot) -> Vec<Badge> {
    let (l, m) = (s.modes.locale, &s.modes);
    let run = match (s.engine.state, m.run_mode) {
        (EngineState::Offline, _) => (T::BadgeNoEngine.text(l).into(), RED),
        (_, RunMode::Unattended) => (run_mode(l, m.run_mode), GEMINI),
        _ => (run_mode(l, m.run_mode), MUTED),
    };
    let (judge, color) = match m.judge_diversity {
        JudgeDiversity::CrossVendor => (T::JudgeCross, GREEN),
        JudgeDiversity::SameVendorDiffModel => (T::JudgeSame, GOLD),
        JudgeDiversity::SingleModel => (T::JudgeSingle, RED),
        _ => (T::JudgeNone, RED),
    };
    let mut all = vec![
        run,
        (judge.text(l).into(), color),
        approval(l, m.approval_default),
    ];
    if s.engine.stops.iter().any(|stop| stop.scope == "all") {
        all.push((T::BadgeStopped.text(l).into(), RED));
    } else if s.engine.state == EngineState::Paused {
        all.push((T::BadgePaused.text(l).into(), RED));
    }
    all
}

pub(super) fn run_mode(l: Locale, mode: RunMode) -> String {
    word(
        l,
        match mode {
            RunMode::Unattended => MessageKey::ValueRunModeUnattended,
            _ => MessageKey::ValueRunModeForeground,
        },
    )
}

pub(super) fn approval(l: Locale, mode: ApprovalMode) -> Badge {
    match mode {
        ApprovalMode::Auto => (word(l, MessageKey::ValueApprovalAuto), CLAUDE),
        _ => (word(l, MessageKey::ValueApprovalReviewImportant), MUTED),
    }
}

/// The product that an account pays for.
pub(super) fn product(vendor: &str) -> String {
    match vendor {
        "anthropic" => "Claude".into(),
        "google" => "Gemini".into(),
        "openai" => "Codex".into(),
        vendor => plain(vendor),
    }
}

/// The name of an account: its product, and its own name where the product has two.
pub(super) fn account(rows: &[LimitRow], row: &LimitRow) -> String {
    let name = product(&row.vendor);
    let twin = |r: &LimitRow| r.vendor == row.vendor && r.account != row.account;
    if rows.iter().any(twin) {
        format!("{name}({})", plain(&row.account))
    } else {
        name
    }
}

pub(super) fn window(l: Locale, name: &str) -> String {
    match name {
        "weekly" | "seven_day" => T::WindowWeek.text(l).into(),
        "5h" | "five_hour" => T::WindowHours.text(l).into(),
        other => plain(other),
    }
}

/// An account's usage as far as the engine knows it (§26.1). A missing value is named as missing.
fn limit(l: Locale, s: &Snapshot, row: &LimitRow) -> Badge {
    let name = account(&s.limits, row);
    let text = match (row.knowledge, row.used_pct) {
        (QuotaKnowledge::Exact, Some(used)) => Some((T::LimitExact, used)),
        (QuotaKnowledge::LowerBound, Some(used)) => Some((T::LimitAtLeast, used)),
        _ => None,
    };
    let Some(((text, used), at)) = text.zip(row.observed_at) else {
        let cap = row.concurrency_cap.map(|n| n.to_string());
        let text = match &cap {
            Some(n) => T::LimitCareful.fill(l, &[("name", &name), ("n", n)]),
            None => T::LimitUnknown.fill(l, &[("name", &name)]),
        };
        return (text, MUTED);
    };
    let window = window(l, row.window.as_deref().unwrap_or_default());
    let values = [
        ("name", &*name),
        ("window", &window),
        ("n", &format!("{used:.0}")),
        ("time", &duration(l, s.at - at)),
    ];
    (text.fill(l, &values), TEXT)
}

fn reserve(l: Locale, s: &Snapshot) -> Option<Badge> {
    let n = s.modes.human_reserve_pct;
    if n <= 0 || s.limits.is_empty() {
        return None;
    }
    let unknown = |r: &LimitRow| r.used_pct.is_none() || r.knowledge == QuotaKnowledge::Unknown;
    let (text, color) = if s.limits.iter().any(unknown) {
        (T::ReserveUnknown, GOLD)
    } else {
        (T::ReserveKept, MUTED)
    };
    Some((text.fill(l, &[("n", &n.to_string())]), color))
}

pub(super) fn commander(l: Locale, state: CommanderState) -> &'static str {
    match state {
        CommanderState::NotYet => T::CommanderNotYet,
        CommanderState::Off => T::CommanderOff,
        CommanderState::Starting => T::CommanderStarting,
        CommanderState::Running => T::CommanderOn,
        CommanderState::Replacing => T::CommanderReplacing,
        _ => T::CommanderGone,
    }
    .text(l)
}

/// The share of checking: what is wanted, and what it is now, as far as anything is recorded.
pub(super) fn share(l: Locale, text: T, share: &VerifyShare) -> String {
    let now = share.actual.map(|n| format!("{:.0}%", n * 100.0));
    let now = now.unwrap_or_else(|| "-".into());
    let target = format!("{:.0}", share.target * 100.0);
    text.fill(l, &[("now", &now), ("target", &target)])
}

fn makeup(l: Locale, s: &Snapshot) -> Vec<(u8, String)> {
    let o = &s.orchestration;
    let mode = run_mode(l, o.run_mode);
    let version = plain(&o.engine_version);
    let mut parts = vec![
        (3, T::Makeup.text(l).to_owned()),
        (
            4,
            T::MakeupEngine.fill(l, &[("version", &version), ("mode", &mode)]),
        ),
        (5, commander(l, o.commander.state).into()),
    ];
    // The first route that a role can use now is the one it picks.
    let role = |name: &str| {
        let role = o.roles.iter().find(|r| r.role == name)?;
        let model = role.models.first()?;
        let seen = model.confidence == ModelConfidence::ServedConfirmed && !model.mismatch;
        let mark = if seen { " ✓" } else { "" };
        Some(format!("{}{mark}", model_name(model)?))
    };
    if let Some(model) = role("plan") {
        parts.push((2, T::MakeupPlan.fill(l, &[("model", &model)])));
    }
    let counts = o.workers_by_model.iter().filter(|m| m.running > 0);
    let counts: Vec<String> = counts
        .map(|m| format!("{}×{}", plain(&m.label), m.running))
        .collect();
    if !counts.is_empty() {
        parts.push((0, T::MakeupWork.fill(l, &[("models", &counts.join(" "))])));
    } else if s.counters.running == 0 {
        parts.push((0, T::MakeupIdle.text(l).into()));
    }
    if let Some(model) = role("verify") {
        parts.push((0, T::MakeupJudge.fill(l, &[("model", &model)])));
    }
    parts.push((6, share(l, T::MakeupShare, &o.verify_share)));
    parts.push((1, T::MakeupMore.text(l).into()));
    parts
}
