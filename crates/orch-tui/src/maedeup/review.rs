//! The reader and the approval gate use the very same wrapped paragraph.
use super::{Maedeup, Source, metrics, theme::*};
use crate::i18n::ScreenText as T;
use orch_contract::Locale;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};
use std::cell::Cell;

fn field<'a>(l: Locale, label: &'a str, value: &'a str) -> Line<'a> {
    let tint = match label {
        label if label == T::FieldRisk.text(l) => RED,
        label if label == T::FieldUndo.text(l) => GOLD,
        "승인 후" | "복구 방법" => GOLD,
        _ => MUTED,
    };
    let pad = 14usize.saturating_sub(Line::from(label).width()).max(2);
    Line::from(vec![
        span(label, tint),
        span(" ".repeat(pad), MUTED),
        span(value, TEXT),
    ])
}

pub(super) fn body(
    ui: &Maedeup,
    place: &Cell<u16>,
    r: Rect,
    b: &mut Buffer,
    lines: Vec<Line<'_>>,
    review: bool,
) -> bool {
    let p = Paragraph::new(lines).wrap(Wrap { trim: true });
    let len = p.line_count(r.width);
    let limit = len.saturating_sub(usize::from(r.height));
    let max_scroll = u16::try_from(limit).unwrap_or(u16::MAX);
    let offset = place.get().min(max_scroll);
    place.set(offset);
    let finished = usize::from(offset) == limit;
    ui.view.set(super::View {
        max_scroll,
        page_rows: r.height.saturating_sub(1).max(1),
        review_finished: review && finished,
        ..ui.view.get()
    });
    p.scroll((offset, 0)).render(r, b);
    finished
}

pub(super) fn decision(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    let l = ui.locale;
    let d = &ui.board.decisions[ui.selected];
    let (title, tone) = if d.deferred {
        (T::ReviewHeld.text(l), GOLD)
    } else if d.fyi {
        (T::Fyi.text(l), MUTED)
    } else if ui.can_choose(d) {
        (T::ReviewDecision.text(l), GOLD)
    } else {
        (T::HomeReadOnly.text(l), MUTED)
    };
    // Keep the reviewed target and its risk pinned even on the last page of a diff.
    let prefix = format!(
        "◆ {title} {}/{} · ",
        ui.selected + 1,
        ui.board.decisions.len()
    );
    let suffix = format!(" · {}", d.warning());
    let x = Line::from(prefix.as_str()).width() as u16;
    let available = r
        .width
        .saturating_sub(x + Line::from(suffix.as_str()).width() as u16);
    let width = available.min(
        Line::from(d.subject.as_str())
            .width()
            .min(u16::MAX as usize) as u16,
    );
    line(b, r, 0, prefix, tone);
    clipped(b, area(r, x, 0, width, 1), 0, &d.subject, WHITE);
    line(b, area(r, x + width, 0, r.width, 1), 0, suffix, GOLD);
    let timing = if d.fyi { T::TimeAgo } else { T::ReviewWaits };
    let mut timing = timing.fill(l, &[("time", &d.age)]);
    if let Some((_, context)) = d.risk.split_once(" · ") {
        timing.push_str(&format!(" · {context}"));
    }
    let mut lines = vec![
        Line::from(span(d.title.as_str(), WHITE)),
        Line::from(span(timing, MUTED)),
        Line::default(),
        Line::from(span(d.detail.as_str(), TEXT)),
    ];
    for (label, value) in &d.fields {
        if r.height >= 18 {
            lines.push(Line::default());
        }
        lines.push(field(l, label, value));
    }
    if ui.show_diff
        && let Some(diff) = d.diff
    {
        lines.push(Line::default());
        lines.push(Line::from(span("변경 내역 · 시연 예시", WHITE)));
        for s in diff.lines() {
            lines.push(Line::from(span(s, CODEX)));
        }
    }
    let done = body(
        ui,
        &ui.scroll,
        area(r, 0, 1, r.width, r.height - 3),
        b,
        lines,
        true,
    );
    let hint = if !done {
        if ui.show_diff {
            "↓ 더 보기 · 변경 내역 펼침 · d 접기"
        } else if d.diff.is_some() {
            "↓ 더 보기 · PgDn 다음 쪽 · d 변경 내역"
        } else {
            T::ReviewMore.text(l)
        }
    } else if ui.source != Source::Demo {
        T::ReviewReadOnly.text(l)
    } else if d.deferred {
        "보류 중 · x로 해제한 뒤 승인할 수 있어요."
    } else if d.diff.is_some() {
        if ui.show_diff {
            "d 변경 내역 접기 · ← → 다른 결정"
        } else {
            "d 변경 내역 보기 · ← → 다른 결정"
        }
    } else {
        "← → 다른 결정 · 시연 전용"
    };
    line(b, r, r.height - 1, hint, if done { MUTED } else { GOLD });
    if ui.source != Source::Demo {
        T::ReviewKeys.text(l)
    } else if d.deferred {
        "↑↓ 스크롤    x 보류 해제    Esc 홈"
    } else if !done {
        "↑↓ 스크롤    x 보류    Esc 홈"
    } else {
        "Enter 시연 승인    x 보류    Esc 홈"
    }
}

pub(super) fn measurement(bytes: Option<u64>) -> String {
    match bytes {
        None => "—".into(),
        Some(v) if v >= 1 << 30 => format!("{:.2} GiB", v as f64 / 1073741824.0),
        Some(v) if v >= 1 << 20 => format!("{:.1} MiB", v as f64 / 1048576.0),
        Some(v) => format!("{} KiB", v.div_ceil(1024)),
    }
}
fn header(label: &str) -> Line<'_> {
    Line::from(span(label, WHITE))
}

pub(super) fn bottlenecks(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    let l = ui.locale;
    let board = &ui.board;
    let total = board.blockers.len();
    let title = match ui.source {
        Source::Snapshot if board.partial => format!("병목 {total}건 · P0 실행·대기 현황"),
        Source::Snapshot => T::BlockersCount.fill(l, &[("n", &total.to_string())]),
        Source::Offline => T::BlockersOffline.text(l).into(),
        Source::Demo => format!("대기 원인 {total}건  ·  자원 현황"),
    };
    line(b, r, 0, title, WHITE);
    let demo = ui.source == Source::Demo;
    let goals: Vec<_> = board
        .goals
        .iter()
        .map(|g| {
            let [done, all] = [g.merged, g.total].map(|n| n.to_string());
            let cards = T::BlockersGoalCards.fill(l, &[("done", &done), ("all", &all)]);
            format!("{} · {cards}", g.states.join(" · "))
        })
        .collect();
    let mut lines = Vec::new();
    if board.stopped && demo {
        lines.push(Line::from(span(
            "전체 정지 중 · 홈에서 Enter로 재개할 수 있습니다.",
            RED,
        )));
    }
    if board.blockers.is_empty() {
        lines.push(header(if ui.source == Source::Offline {
            T::BlockersWaiting.text(l)
        } else {
            T::NoBlocker.text(l)
        }));
    }
    for (i, reason) in board.blockers.iter().enumerate() {
        // Snapshot rows already point at the matching decision number.
        // A second number would conflict as soon as two decisions share a card.
        let label = if ui.source == Source::Snapshot {
            format!("◆ {reason}")
        } else {
            format!("◆ {}  {reason}", i + 1)
        };
        lines.push(Line::from(span(label, if i == 0 { GOLD } else { TEXT })));
        if demo && !board.stopped {
            let next = if reason.starts_with("결정") {
                "Enter로 C0045 검토 · 승인하면 뒤의 두 카드가 시작됩니다."
            } else if reason.starts_with("메모리") {
                "C0053 · C0054 대기 중 · 기존 작업이 끝난 뒤 여유 메모리를 확인하세요."
            } else {
                "판정 대기 2장 · 진행 중인 교차 판정이 끝나면 순서대로 시작합니다."
            };
            lines.push(Line::from(span(format!("     {next}"), MUTED)));
        }
        lines.push(Line::default());
    }
    // The counters describe work in progress, not independent failures.
    if let Some((judging, queued)) = board.queue
        && (judging > 0 || queued > 0)
    {
        let [judging, queued] = [judging, queued].map(|n| n.to_string());
        let text = T::BlockersQueue.fill(l, &[("judging", &judging), ("queued", &queued)]);
        lines.push(Line::from(span(text, MUTED)));
    }
    if board.unconfirmed > 0 {
        lines.push(Line::from(span(
            format!(
                "실행 기록 {}건은 프로세스가 확인되지 않아 실측에서 제외했습니다.",
                board.unconfirmed
            ),
            GOLD,
        )));
    }
    if let Some(seconds) = board.heartbeat_age {
        lines.push(Line::from(span(
            T::BlockersSignal.fill(l, &[("n", &seconds.to_string())]),
            MUTED,
        )));
        lines.push(Line::default());
    }
    if !ui.local.is_empty() {
        lines.push(Line::from(span(
            T::BlockersMemory.fill(l, &[("metric", metrics::metric(l))]),
            WHITE,
        )));
        if board.single_turn || board.jobs.iter().any(|job| job.memory_key.is_some()) {
            lines.push(Line::from(vec![
                span("C Claude   ", CLAUDE),
                span("X Codex   ", CODEX),
                span("G agy (Gemini 등)", GEMINI),
            ]));
        }
        for item in &ui.local {
            lines.push(Line::from(vec![
                span(item.label.as_str(), agent_color(&item.label)),
                if item.bytes.is_some() {
                    span(format!("   {}", measurement(item.bytes)), TEXT)
                } else {
                    span(format!("   {}", T::MemUnread.text(l)), MUTED)
                },
            ]));
        }
        lines.push(Line::default());
    }
    if demo && ui.local.is_empty() {
        lines.push(header("에이전트 메모리 · 예시"));
        for res in &board.resources {
            let c = agent_color(&res.name);
            if let Some(used) = res.used_gib {
                lines.push(Line::from(vec![
                    span(res.name.as_str(), c),
                    span(format!("   {used:.1} GiB   "), WHITE),
                    span(res.note.as_str(), TEXT),
                ]));
            }
        }
        lines.push(Line::default());
        lines.push(header(
            "예시 · 전체 16 GiB   사용 10.4   여유 5.6   예약 3.2",
        ));
    } else if !demo && !board.resources.is_empty() {
        lines.push(header(T::BlockersHosts.text(l)));
        for res in &board.resources {
            lines.push(field(l, &res.name, &res.note));
        }
    }
    if ui.source == Source::Snapshot && !board.partial && !board.single_turn {
        lines.push(Line::default());
        lines.push(header(T::Goal.text(l)));
        for (goal, note) in board.goals.iter().zip(&goals) {
            lines.push(field(l, &goal.title, note));
        }
        if board.goals.is_empty() {
            lines.push(Line::from(span(T::BlockersNoGoal.text(l), MUTED)));
        }
        lines.push(Line::default());
        lines.push(header(T::BlockersLimits.text(l)));
        for (name, note) in &board.limits {
            lines.push(field(l, name, note));
        }
        if board.limits.is_empty() {
            lines.push(Line::from(span(T::BlockersNoLimits.text(l), MUTED)));
        }
    }
    let done = body(
        ui,
        &ui.scroll,
        area(r, 0, 2, r.width, r.height - 3),
        b,
        lines,
        false,
    );
    if !done {
        line(b, r, r.height - 1, T::BlockersMore.text(l), GOLD);
    }
    if ui.can_review_blocker() {
        T::BlockersKeysReview.text(l)
    } else if ui.source == Source::Snapshot && !board.decisions.is_empty() {
        T::BlockersKeysHome.text(l)
    } else {
        T::BlockersKeys.text(l)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_mock::MockEngine;

    #[test]
    fn compact_stopped_card_points_to_the_decision_on_one_line() {
        let engine = MockEngine::load("home_stopped").unwrap();
        let ui = Maedeup::from_snapshot(Some(engine.state()));
        let area = Rect::new(0, 0, 44, 10);
        let mut buffer = Buffer::empty(area);
        let footer = bottlenecks(&ui, area, &mut buffer);
        let row = |y: u16| {
            (0..area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .replace(' ', "")
        };
        assert!(row(0).ends_with("표시"));
        assert!(row(2).ends_with("결정1번"));
        assert!(row(3).is_empty());
        assert!(Line::from(footer).width() <= usize::from(area.width));
    }
}
