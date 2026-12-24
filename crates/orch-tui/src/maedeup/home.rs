//! Responsive home. Allocate space for decisions and status before optional rows.
use super::{
    Goal, Hit, Maedeup, Source, View, layout::Layout, mapping::RUNNING, metrics, nuri::Nuri,
    review::measurement, theme::*,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::Widget,
};
use std::iter::once;

pub(super) fn draw(ui: &Maedeup, outer: Rect, b: &mut Buffer) {
    let data = &ui.board;
    let p = ui.prefs;
    let width = outer.width.min(148);
    let a = area(outer, (outer.width - width) / 2, 0, width, outer.height);
    let mut heading = brand();
    heading.push_span(span("  ", WHITE));
    heading.push_span(ui.source_tag());
    let state = if data.stopped && ui.source == Source::Demo {
        "멈춤"
    } else {
        &data.status
    };
    let mut right = if ui.source == Source::Offline {
        Line::default()
    } else {
        Line::from(vec![
            span(format!("병합 {}  ", data.merged), TEXT),
            span(
                format!("엔진 {state} "),
                if data.stopped { RED } else { MUTED },
            ),
        ])
    };
    if right.width() + heading.width() + 8 > usize::from(a.width) {
        right = Line::from(span(
            format!("엔진 {state} "),
            if data.stopped { RED } else { MUTED },
        ));
    }
    let rw = right.width() as u16;
    bar(b, a, 0, Line::default());
    if let Some(notice) = ui.connection_notice {
        bar(
            b,
            a,
            0,
            Line::from(vec![ui.source_tag(), span(format!("  {notice}"), GOLD)]),
        );
    } else {
        let x = heading.width() as u16 + 2;
        row(b, area(a, 0, 0, a.width - rw - 1, 1), 0, heading);
        let available = a.width.saturating_sub(rw + x + 1);
        if available >= 4 {
            clipped(b, area(a, x, 0, available, 1), 0, &data.project, WHITE);
        }
        row(b, area(a, a.width - rw, 0, rw, 1), 0, right);
    }
    if ui.source == Source::Offline {
        line(b, a, 3, "  엔진 연결을 기다리고 있어요.", WHITE);
        line(b, a, 5, "  이전 카드와 결정을 숨겼습니다.", MUTED);
        if p.memory && !ui.local.is_empty() {
            let rows = a.height.saturating_sub(8).min(3);
            if rows > 0 {
                resources(ui, area(a, 1, 7, a.width - 2, rows), b);
            }
        }
        line(
            b,
            a,
            a.height - 1,
            "  t 자원   o 설정   ? 도움   q 종료",
            TEXT,
        );
        return;
    }

    let bottom = 1 + u16::from(p.blockers || data.stopped);
    let count = data.decisions.len();
    let plan = Layout::home(ui, a.height);
    if let Some(facts) = &data.facts {
        let r = area(a, 1, 1, a.width - 2, plan.facts);
        if plan.facts > 0 {
            row(b, r, 0, facts.badges(r.width));
        }
        if plan.facts > 1 {
            clipped(b, r, 1, &facts.makeup(r.width), MUTED);
        }
    }
    let top = 1 + plan.facts + plan.banners;
    let body = area(a, 1, top, a.width - 2, a.height - top - bottom);
    for (i, banner) in ui.banners().take(plan.banners.into()).enumerate() {
        let r = area(a, 1, 1 + plan.facts + i as u16, a.width - 2, 1);
        let key = match banner.key {
            "" => Line::default(),
            key => Line::from(span(format!(" · {key}"), WHITE)),
        };
        let text = Line::from(banner.text.as_str()).width() as u16;
        let text = text.min(r.width.saturating_sub(key.width() as u16));
        clipped(b, area(r, 0, 0, text, 1), 0, &banner.text, GOLD);
        row(b, area(r, text, 0, r.width - text, 1), 0, key);
    }
    let Layout {
        hero,
        decision,
        memory,
        gaps,
        ..
    } = plan;
    let tasks = plan.visible > 0;
    let mut y = hero + gaps[0];
    summary(ui, area(body, 0, 0, body.width, hero), b);
    if decision > 0 {
        decisions(ui, area(body, 0, y, body.width, decision), b);
        y += decision + gaps[1];
    }
    let rows = area(
        body,
        0,
        y,
        body.width,
        body.height.saturating_sub(y + memory + gaps[2]),
    );
    if tasks {
        jobs(ui, rows, b, plan);
    } else if !rows.is_empty() {
        if !p.details && p.expanded && count > 0 {
            focused(ui, rows, b, decision.saturating_sub(5) as usize);
        }
        let msg = if p.details && !data.jobs.is_empty() {
            // There is no room for them now, and the summary counts them.
            ""
        } else if data.partial && data.jobs.is_empty() {
            "  현재 표시할 실행·대기 카드가 없습니다."
        } else if data.jobs.is_empty() {
            "  열린 카드가 없습니다."
        } else {
            "  o 화면 설정에서 카드 표시"
        };
        line(b, rows, rows.height - 1, msg, MUTED);
    }
    if memory > 0 {
        resources(
            ui,
            area(body, 0, body.height - memory, body.width, memory),
            b,
        );
    }
    if bottom == 2 {
        let r = area(a, 0, a.height - 2, a.width, 1);
        let label = if data.stopped {
            "전체 멈춤"
        } else {
            data.blockers
                .first()
                .map_or("확인된 병목 없음", String::as_str)
        };
        bar(b, r, 0, Line::from(span("  병목", WHITE)));
        let text = if a.width < 64 && ui.source == Source::Snapshot {
            label.split_once(" · 결정 ").map_or(label, |(why, _)| why)
        } else if a.width < 64 && ui.can_review_blocker() {
            "결정 18분 · C0045 → 대기 2장"
        } else if a.width < 86 && !data.stopped && ui.can_review_blocker() {
            "C0045 결정 대기 18분 · C0049와 C0050 대기"
        } else {
            label
        };
        clipped(
            b,
            area(r, 8, 0, a.width - 15, 1),
            0,
            text,
            if data.blockers.is_empty() && !data.stopped {
                TEXT
            } else {
                GOLD
            },
        );
        line(b, area(r, a.width - 6, 0, 6, 1), 0, "t 보기", MUTED);
    }
    let mut keys = Line::default();
    if data.stopped && ui.source == Source::Demo {
        keys.push_span(span("Enter 재개  ", GOLD));
    } else if count > 0 {
        keys.push_span(span(format!("↑↓ 선택  {}  ", ui.enter_does()), GOLD));
    }
    if a.width < 64 && tasks && ui.view.get().max_scroll > 0 {
        let hint = if ui.job_offset == 0 {
            "PgDn"
        } else if ui.job_offset >= usize::from(ui.view.get().max_scroll) {
            "PgUp"
        } else {
            "PgUp/Dn"
        };
        keys = Line::from(vec![
            span(
                if data.stopped && ui.source == Source::Demo {
                    "Enter 재개 ".into()
                } else if count > 0 || ui.cards_focused() {
                    format!("↑↓ {} ", ui.enter_does())
                } else {
                    String::new()
                },
                GOLD,
            ),
            span(format!("{hint} 카드 "), WHITE),
            span("o 설정 t 병목 ? q", TEXT),
        ]);
        row(b, a, a.height - 1, keys);
        return;
    }
    for (key, color, show) in [
        (
            if ui.job_offset == 0 {
                "PgDn 카드  "
            } else if ui.job_offset >= usize::from(ui.view.get().max_scroll) {
                "PgUp 카드  "
            } else {
                "PgUp/Dn 카드  "
            },
            WHITE,
            ui.view.get().max_scroll > 0 && tasks,
        ),
        ("o 설정  ", WHITE, true),
        ("t 병목  ", TEXT, true),
        ("? 도움  ", TEXT, a.width >= 56),
        ("q 종료  ", TEXT, true),
        (
            "/ 맡기기  ",
            CODEX,
            ui.source == Source::Demo && !data.stopped,
        ),
        ("! 멈춤  ", RED, ui.source == Source::Demo && !data.stopped),
    ] {
        let s = span(key, color);
        if show && keys.width() + s.width() <= usize::from(a.width) {
            keys.push_span(s);
        }
    }
    row(b, a, a.height - 1, keys);
}

// Give the selected decision the space released by the card table. Avoid
// projecting the action itself: it still requires the full review page.
fn focused(ui: &Maedeup, a: Rect, b: &mut Buffer, room: usize) {
    let data = &ui.board;
    let d = &data.decisions[ui.selected];
    let shown = beside(ui, room);
    let remaining = (data.decisions.len() - 1).saturating_sub(shown.len());
    let rows = usize::from(a.height.saturating_sub(2));
    let show = remaining.min(4).min(rows);
    let extra = rows.saturating_sub(show);
    let mut y = 1;
    if extra >= 5 && !d.fields.is_empty() {
        let space = (extra - 1).min(2 + d.fields.len() * 2) as u16;
        let r = panel(
            b,
            area(a, 0, y, a.width, space),
            span(" 선택한 결정 · 핵심 내용 ", TEXT),
            EDGE,
        );
        let stride = if usize::from(r.height) >= d.fields.len() * 2 {
            2
        } else {
            1
        };
        for (i, (name, value)) in d
            .fields
            .iter()
            .take(usize::from(r.height.div_ceil(stride)))
            .enumerate()
        {
            let y = i as u16 * stride;
            line(
                b,
                r,
                y,
                *name,
                match *name {
                    "위험" => RED,
                    "승인 후" => GOLD,
                    _ => MUTED,
                },
            );
            clipped(b, area(r, 14, y, r.width - 14, 1), 0, value, TEXT);
        }
        y += space + 1;
    }
    for (i, item) in data
        .decisions
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != ui.selected)
        .enumerate()
        .filter_map(|(n, row)| (!shown.contains(&n)).then_some(row))
        .take(show)
    {
        clipped(
            b,
            area(a, 2, y, a.width - 14, 1),
            0,
            &format!(
                "{}   {}{}",
                i + 1,
                if item.deferred { "[보류] " } else { "" },
                item.title
            ),
            TEXT,
        );
        row(
            b,
            area(a, 0, y, a.width - 2, 1),
            0,
            Line::from(span(item.age.as_str(), MUTED)).right_aligned(),
        );
        y += 1;
    }
}

fn goal(b: &mut Buffer, r: Rect, goal: &Goal) {
    // One state fits: what stopped the goal, else what it waits for, else its stage. The count
    // already tells a goal that simply runs.
    let state = goal.states.get(1).or(goal.states.first());
    let state = state.filter(|s| **s != RUNNING);
    let mut count = match state {
        Some(state) => format!("{state} {}/{}", goal.merged, goal.total),
        None => format!("{}/{}", goal.merged, goal.total),
    };
    if let Some(step) = goal.step.as_ref().filter(|_| r.width >= 44) {
        count = format!("{step} · {count}");
    }
    let n = Line::from(count.as_str()).width() as u16;
    // What kind of work it is, and what holds for this goal alone, come before the progress bar.
    // They leave the title its first words, and one that does not fit is left out whole.
    let room = r.width.saturating_sub(n + 1);
    let most = usize::from(room.saturating_sub(11));
    let flags = goal
        .flags
        .iter()
        .map(|(text, color)| (text.as_str(), *color));
    let mut chips = Line::default();
    for (text, color) in once((goal.playbook, CODEX)).chain(flags) {
        let chip = span(text, color);
        let gap = usize::from(!chips.spans.is_empty());
        if text.is_empty() || chips.width() + gap + chip.width() > most {
            continue;
        }
        if gap > 0 {
            chips.push_span(span(" ", TEXT));
        }
        chips.push_span(chip);
    }
    let taken = (chips.width() as u16 + 1).min(room);
    let wide = room >= taken + 25 && goal.total > 0 && state.is_none();
    let left = room - if wide { 9 } else { 0 };
    let title = left.saturating_sub(taken);
    clipped(b, area(r, 0, 0, title, 1), 0, &goal.title, TEXT);
    row(
        b,
        area(r, title + 1, 0, left.saturating_sub(title + 1), 1),
        0,
        chips,
    );
    if wide {
        let filled = if goal.merged == goal.total {
            7
        } else if goal.merged <= 0 {
            0
        } else {
            (goal.merged.saturating_mul(7) / goal.total).clamp(1, 6) as usize
        };
        row(
            b,
            area(r, left + 1, 0, 7, 1),
            0,
            Line::from(vec![
                span("━".repeat(filled), WHITE),
                span("─".repeat(7 - filled), EDGE),
            ]),
        );
    }
    row(b, r, 0, Line::from(span(count, WHITE)).right_aligned());
}

fn summary(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let data = &ui.board;
    let show = ui.prefs.character && a.height == 6;
    if show {
        Nuri {
            mood: ui.mood(),
            tick: ui.frame(),
        }
        .render(area(a, 0, 0, 12, 6), b);
    }
    let x = if show { 14 } else { 1 };
    let goals = ui.prefs.goals && !data.goals.is_empty();
    let tracks = if !goals {
        0
    } else if a.width >= 118 {
        56
    } else if a.width >= 96 {
        40
    } else if a.width >= 75 {
        30
    } else {
        0
    };
    let r = area(a, x, 0, a.width - x - tracks, a.height);
    let y = u16::from(show);
    let count = data.asks();
    let asks = data.decisions.iter().filter(|d| !d.fyi);
    let choices = asks.filter(|d| ui.can_choose(d)).count();
    let (state, c) = if data.stopped {
        ("전체 멈춤".into(), RED)
    } else if ui.celebration.is_some() {
        ("병합 완료 · 두 카드 시작".into(), WHITE)
    } else if data.single_turn {
        if data.unconfirmed != 0 {
            (format!("연결 미확인 {}건", data.unconfirmed), GOLD)
        } else if data.blockers.is_empty() {
            ("작업 현황".into(), TEXT)
        } else {
            ("대기 원인 확인".into(), GOLD)
        }
    } else if count == 0 {
        ("검토할 결정 없음".into(), TEXT)
    } else if choices == 0 {
        (format!("볼 수만 있는 항목 {count}건"), TEXT)
    } else if choices < count {
        let others = count - choices;
        (format!("결정 {choices}건 · 볼 수만 있음 {others}건"), GOLD)
    } else if r.width >= 44 {
        (format!("결정 {count}건이 기다리고 있어요."), GOLD)
    } else {
        (format!("결정 {count}건 대기"), GOLD)
    };
    let name = if ui.prefs.character {
        "누리  "
    } else {
        "현황  "
    };
    row(b, r, y, Line::from(vec![span(name, c), span(state, WHITE)]));
    let cards = data.jobs.len();
    let mut summary = if data.partial {
        match data.running {
            Some(0) if data.unconfirmed != 0 => format!("표시 {cards}장"),
            Some(n) => format!("실행 {n} · 표시 {cards}장"),
            None => format!("표시 {cards}장"),
        }
    } else if data.single_turn && data.unconfirmed != 0 && data.running == Some(0) {
        format!("열린 카드 {cards}장")
    } else if let Some(running) = data.running {
        if r.width < 38 {
            format!("실행 {running} · 열림 {cards}")
        } else {
            format!("실행 {running} · 열린 카드 {cards}")
        }
    } else if data.stopped {
        format!("멈춘 카드 {cards}장")
    } else {
        format!("작업 중 {cards}장")
    };
    if ui.prefs.blockers {
        summary.push_str(&format!(" · 병목 {}건", data.blockers.len()));
    }
    clipped(b, r, y + 1, &summary, MUTED);
    if show {
        let cue = if data.stopped {
            "결정 항목은 유지됩니다."
        } else if let Some(d) = data.decisions.get(ui.selected) {
            if d.deferred {
                "보류 중 · Enter로 다시 검토하세요."
            } else if d.preview_merge {
                if r.width >= 43 {
                    "승인하면 대기 중인 두 작업이 시작돼요."
                } else {
                    "승인 후 두 작업이 시작돼요."
                }
            } else if ui.source == Source::Snapshot {
                "Enter로 결정 사유를 확인하세요."
            } else {
                "Enter로 변경 내용을 확인하세요."
            }
        } else if data.unconfirmed > 0 {
            "실행 기록과 프로세스 연결 확인 필요"
        } else if data.single_turn && data.blockers.is_empty() {
            if ui.local.is_empty() {
                "실행 중 메모리를 표시합니다."
            } else {
                "t 키로 작업자별 메모리 확인"
            }
        } else if data.blockers.is_empty() {
            "검토할 항목이 생기면 알려드릴게요."
        } else {
            "t 키로 대기 원인을 확인하세요."
        };
        clipped(b, r, 3, cue, TEXT);
    }
    if tracks > 0 {
        for (i, g) in data
            .goals
            .iter()
            .take(usize::from((a.height - y).min(3)))
            .enumerate()
        {
            goal(
                b,
                area(a, a.width - tracks + 1, y + i as u16, tracks - 2, 1),
                g,
            );
        }
    } else if goals && a.height >= 3 {
        goal(b, area(r, 0, r.height - 1, r.width, 1), &data.goals[0]);
    }
}

/// Which of the other rows the list shows below the selected one, as places among the others.
fn beside(ui: &Maedeup, room: usize) -> std::ops::Range<usize> {
    let others = ui.board.decisions.len() - 1;
    let start = ui.selected.min(others.saturating_sub(room));
    start..(start + room).min(others)
}

fn decisions(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let all = &ui.board.decisions;
    let item = &all[ui.selected];
    let (turn, tone) = if item.fyi {
        ("참고·정리", EDGE)
    } else if ui.can_choose(item) {
        ("◆ 당신 차례", GOLD)
    } else {
        ("볼 수만 있음", EDGE)
    };
    let asks = ui.board.asks();
    let mut title = format!(" {turn}  {}/{} ", ui.selected + 1, all.len());
    if asks > 0 && asks < all.len() {
        // The two groups share one numbering (§26.4).
        title.push_str(&format!("· 결정 {asks} · 참고 {} ", all.len() - asks));
    }
    let r = panel(b, a, span(title, tone), tone);
    let badge_text = if item.fyi {
        " 참고 "
    } else if item.deferred {
        " 보류 "
    } else if !ui.can_choose(item) {
        " 보기 "
    } else if r.width < 58 {
        " ◆ "
    } else {
        " 확인 "
    };
    let mark = badge(badge_text, GOLD);
    let x = mark.width() as u16 + 1;
    let age_width = (Line::from(item.age.as_str()).width() as u16 + 1).min(14);
    b.set_style(
        area(r, 0, 0, r.width, r.height.min(3)),
        Style::new().bg(Color::from_u32(0x211e16)),
    );
    ui.hits
        .borrow_mut()
        .push((area(r, 0, 0, r.width, 3), Hit::Row(ui.selected)));
    row(b, r, 0, mark);
    clipped(
        b,
        area(r, x, 0, r.width - x - age_width, 1),
        0,
        &item.title,
        WHITE,
    );
    row(
        b,
        r,
        0,
        Line::from(span(item.age.as_str(), GOLD)).right_aligned(),
    );
    if r.height >= 2 {
        let risk = if ui.prefs.expanded {
            item.risk.as_str()
        } else {
            item.warning()
        };
        clipped(b, r, 1, risk, GOLD);
    }
    if r.height >= 3 {
        let hint = if ui.cards_focused() {
            ""
        } else if !ui.row_keys.is_empty() {
            ui.row_keys.as_str()
        } else if ui.board.stopped && ui.source == Source::Demo {
            "Enter 재개"
        } else if item.deferred {
            "Enter 보류 검토"
        } else {
            "Enter 검토"
        };
        let w = if r.width >= 73 {
            (Line::from(hint).width() as u16 + 2).clamp(17, r.width / 2)
        } else {
            0
        };
        clipped(b, area(r, 0, 2, r.width - w, 1), 0, &item.detail, TEXT);
        if w > 0 {
            let a = area(r, r.width - w, 2, w, 1);
            row(b, a, 0, Line::from(span(hint, WHITE)).right_aligned());
        }
    }
    let shown = beside(ui, usize::from(r.height.saturating_sub(3)));
    for (i, (index, d)) in all
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != ui.selected)
        .skip(shown.start)
        .take(shown.len())
        .enumerate()
    {
        let title = format!(
            " {}   {}{}",
            index + 1,
            if d.deferred { "[보류] " } else { "" },
            d.title
        );
        let y = i as u16 + 3;
        ui.hits
            .borrow_mut()
            .push((area(r, 0, y, r.width, 1), Hit::Row(index)));
        let tone = if d.fyi { MUTED } else { TEXT };
        clipped(b, area(r, 0, y, r.width - 12, 1), 0, &title, tone);
        row(
            b,
            r,
            y,
            Line::from(span(d.age.as_str(), MUTED)).right_aligned(),
        );
    }
}
fn jobs(ui: &Maedeup, a: Rect, b: &mut Buffer, plan: Layout) {
    let jobs = &ui.board.jobs;
    let total = jobs.len();
    let Layout {
        frame: framed,
        legend,
        stride,
        ..
    } = plan;
    let visible = usize::from(plan.visible);
    let top = 1;
    let max = total.saturating_sub(visible);
    let start = ui.first_card(visible);
    let focused = ui.cards_focused();
    ui.view.set(View {
        max_scroll: u16::try_from(max).unwrap_or(u16::MAX),
        page_rows: plan.visible,
        ..ui.view.get()
    });
    let inner = if framed {
        panel(
            b,
            a,
            span(
                format!(
                    " 카드 {}–{} / {}  ·  {} ",
                    start + 1,
                    total.min(start + visible),
                    total,
                    if ui.source == Source::Demo {
                        "결정 대기 별도"
                    } else {
                        "문제 카드 우선"
                    }
                ),
                TEXT,
            ),
            EDGE,
        )
    } else {
        a
    };
    let keys = span(format!(" {} ", ui.card_keys), WHITE);
    let free = usize::from(a.width).saturating_sub(40);
    if framed && !ui.card_keys.is_empty() && keys.width() <= free {
        let r = area(a, 1, 0, a.width - 2, 1);
        row(b, r, 0, Line::from(keys).right_aligned());
    }
    let w = inner.width;
    let timeline = plan.timeline_width(a.width + 2, ui.prefs);
    // Labels supplied by --agent-pid cannot contain the middle dot. Only a
    // current, validated card + attempt pair can produce a row key.
    let reading = |job: &super::Job| {
        let key = job.memory_key.as_ref()?;
        ui.local.iter().find(|sample| &sample.label == key)
    };
    let memory =
        if ui.prefs.memory && !ui.local.is_empty() && jobs.iter().any(|job| reading(job).is_some())
        {
            11
        } else {
            0
        };
    let title = ((w - 12 - timeline - memory) / 2).min(38);
    let flow = 12 + title;
    let status = if !framed {
        format!("{}–{} / {}", start + 1, (start + visible).min(total), total)
    } else {
        "현재 상태".to_owned()
    };
    line(b, inner, 0, "카드    AI  작업", MUTED);
    if timeline > 0 {
        line(
            b,
            area(inner, flow, 0, timeline, 1),
            0,
            if timeline == 35 {
                "계획 수락 구현 검사 증거 판정 병합"
            } else {
                "진행 단계"
            },
            MUTED,
        );
    }
    let memory_column = |y| area(inner, w - memory, y, memory, 1);
    clipped(
        b,
        area(inner, flow + timeline, 0, w - memory - flow - timeline, 1),
        0,
        &status,
        MUTED,
    );
    if memory > 0 {
        row(
            b,
            memory_column(0),
            0,
            Line::from(span("메모리", MUTED)).right_aligned(),
        );
    }
    if legend {
        let mut key = Line::from(vec![span(
            if timeline == 35 {
                "● 완료  ◐ 진행  × 실패  ○ 대기     "
            } else {
                "에이전트    "
            },
            MUTED,
        )]);
        key.push_span(span("C Claude   ", CLAUDE));
        key.push_span(span("X Codex   ", CODEX));
        key.push_span(span(
            if ui.source == Source::Demo {
                "G Gemini"
            } else {
                "G agy"
            },
            GEMINI,
        ));
        row(b, inner, inner.height - 1, key);
    }
    for (i, j) in jobs.iter().skip(start).take(visible).enumerate() {
        let y = top + i as u16 * stride;
        ui.hits
            .borrow_mut()
            .push((area(inner, 0, y, w, 1), Hit::Card(j.id.clone())));
        if j.issue {
            b.set_style(
                area(inner, 0, y, w, 1),
                Style::new().bg(Color::from_u32(0x20161f)),
            );
        }
        let paint =
            |b: &mut Buffer, x, width, s: &str, c| clipped(b, area(inner, x, y, width, 1), 0, s, c);
        let picked = focused && ui.card.as_ref() == Some(&j.id);
        let color = match (picked, j.issue) {
            (true, _) => WHITE,
            (_, true) => RED,
            _ => MUTED,
        };
        paint(b, 0, 7, &j.id, color);
        if picked {
            line(b, area(inner, 6, y, 1, 1), 0, "▸", WHITE);
        }
        let color = agent_color(&j.agent);
        paint(b, 8, 3, &j.agent, color);
        paint(b, 12, title - 1, &j.title, TEXT);
        if timeline == 14 && j.stage < 7 {
            let stage = ["계획", "수락", "구현", "검사", "증거", "판정", "병합"][j.stage];
            paint(
                b,
                flow,
                timeline,
                &format!("{}  {}/7", stage, j.stage + 1),
                color,
            );
        } else if timeline == 35 && j.stage < 7 {
            let step = timeline / 7;
            for k in 0..7 {
                let (mark, c) = if k < j.stage {
                    ("●", color)
                } else if k > j.stage {
                    ("○", EDGE)
                } else if ui.board.stopped {
                    ("■", MUTED)
                } else if j.issue {
                    ("×", RED)
                } else {
                    ("◐", WHITE)
                };
                let x = flow + k as u16 * step;
                paint(b, x, 1, mark, c);
                if k < 6 {
                    paint(
                        b,
                        x + 1,
                        step - 1,
                        if step == 5 { "────" } else { "──" },
                        EDGE,
                    );
                }
            }
        }
        let (detail, tint) = if ui.board.stopped {
            ("멈춤", MUTED)
        } else {
            (j.detail.as_str(), if j.issue { RED } else { TEXT })
        };
        let status = if j.issue
            && ui.source == Source::Demo
            && !ui.board.stopped
            && w - flow - timeline < 21
        {
            "실패 2 · 재시도"
        } else {
            detail
        };
        let mut available = w - flow - timeline;
        if memory > 0
            && let Some(sample) = reading(j)
        {
            available -= memory;
            let value = measurement(sample.bytes);
            let tint = if sample.bytes.is_some() { WHITE } else { MUTED };
            row(
                b,
                memory_column(y),
                0,
                Line::from(span(value, tint)).right_aligned(),
            );
        }
        let status = if available < 16 && !j.issue && memory > 0 {
            if status.ends_with("연결 미확인") {
                "연결 미확인"
            } else {
                status
                    .split_once(" · ")
                    .map_or(status, |(action, _)| action)
            }
        } else {
            status
        };
        let x = flow + timeline;
        let object = j
            .object
            .as_ref()
            .filter(|_| available >= 16 && !ui.board.stopped);
        let mut text = status.to_owned();
        if let Some(object) = object {
            text.push_str(&format!(" · {object}"));
        }
        paint(b, x, available, &text, tint);
        // The name of the model is the first thing to go in a narrow window (§26.12).
        let used = Line::from(text).width() as u16;
        if let Some(model) = &j.model {
            let model = format!(" · {model}");
            if used + Line::from(model.as_str()).width() as u16 <= available {
                paint(b, x + used, available - used, &model, MUTED);
            }
        }
    }
}

fn resources(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let demo = ui.source == Source::Demo;
    let local = !ui.local.is_empty();
    let measured = ui.local.iter().filter(|item| item.bytes.is_some()).count();
    let host = local.then(|| unsure_host(ui)).flatten();
    let header = if let Some(host) = &host {
        let readings = if measured == 0 {
            "작업자 측정 불가".to_owned()
        } else {
            format!("실측 {measured}/{}", ui.local.len())
        };
        let full = format!(
            " 메모리 · {host} · {} · 하위 포함 · {readings} ",
            metrics::METRIC
        );
        if Line::from(full.as_str()).width() + 2 <= usize::from(a.width) {
            full
        } else {
            format!(" 메모리 · {host} · {readings} ")
        }
    } else if local {
        if measured == 0 {
            " 로컬 프로세스 · 메모리 측정 불가 ".into()
        } else {
            format!(
                " 메모리 · {} · 하위 포함 · 실측 {measured}/{} ",
                metrics::METRIC,
                ui.local.len()
            )
        }
    } else if demo {
        if a.width >= 74 {
            " 에이전트 메모리 · GiB · 예시 · 최댓값 기준 ".into()
        } else {
            " 메모리 · GiB · 예시 ".into()
        }
    } else if ui.board.single_turn {
        " 에이전트 메모리 ".into()
    } else {
        " 호스트 메모리 · 에이전트별 측정 없음 ".into()
    };
    let r = if a.height >= 3 {
        panel(b, a, span(header, TEXT), EDGE)
    } else if let Some(host) = &host {
        let label = format!("메모리 · {host}  ");
        let x = Line::from(label.as_str()).width() as u16;
        bar(b, a, 0, Line::default());
        // Room for the longest reading and the count of the others. Half a reading misleads,
        // and the panel behind `t` has them all.
        if a.width < x.saturating_add(18) {
            clipped(b, a, 0, label.trim_end(), TEXT);
            return;
        }
        line(b, a, 0, label, TEXT);
        area(a, x, 0, a.width - x, 1)
    } else {
        let label = if local {
            if measured > 0 {
                "메모리 실측  "
            } else {
                "측정 불가  "
            }
        } else if demo {
            if a.width >= 53 {
                "메모리 예시 · GiB  "
            } else {
                "램 예시 GiB "
            }
        } else if ui.board.single_turn {
            "메모리  "
        } else {
            "호스트 메모리 "
        };
        let x = Line::from(label).width() as u16;
        bar(b, a, 0, Line::from(span(label, MUTED)));
        area(a, x, 0, a.width - x, 1)
    };
    if local {
        local_memory(ui, r, b);
        return;
    }
    let data = &ui.board.resources;
    let Some(first) = data.first() else {
        line(
            b,
            r,
            0,
            if ui.board.single_turn {
                "측정할 로컬 작업자 없음"
            } else {
                "측정값 없음"
            },
            MUTED,
        );
        return;
    };
    if !demo {
        let summary = if r.width >= 55 {
            format!("{}   ·   {}   ·   t 상세", first.name, first.note)
        } else if data.len() > 1 || first.name != "local" {
            format!("{} · {}", first.name, first.note)
        } else {
            first.note.clone()
        };
        clipped(b, r, 0, &summary, TEXT);
        return;
    }
    // Relative lengths compare the displayed agents, never a configured limit.
    let peak = data
        .iter()
        .filter_map(|r| r.used_gib)
        .fold(0.0_f64, f64::max);
    // The final sample doesn't need a trailing separator at the right edge.
    let width = (r.width + 1) / data.len() as u16;
    for (i, res) in data.iter().enumerate() {
        let c = agent_color(&res.name);
        let x = i as u16 * width;
        if let Some(v) = res.used_gib {
            let mut label = Line::from(vec![
                span(format!("{} ", res.name), c),
                span(format!("{v:.1} "), WHITE),
            ]);
            if a.height >= 3 && width >= 13 && peak > 0. {
                let slots = usize::from(width - 9);
                let fill = ((v / peak) * slots as f64).round() as usize;
                label.push_span(span("▰".repeat(fill), c));
                label.push_span(span("▱".repeat(slots.saturating_sub(fill)), EDGE));
            }
            row(b, area(r, x, 0, width, 1), 0, label);
        }
    }
}

/// The first host whose memory is not known to be normal. The readings of the workers say
/// nothing about it. Only a snapshot of the engine reports on hosts, and one that lists none
/// has no state to correct.
fn unsure_host(ui: &Maedeup) -> Option<String> {
    if ui.source != Source::Snapshot || ui.board.single_turn || ui.board.partial {
        return None;
    }
    let hosts = &ui.board.resources;
    let host = hosts.iter().find(|h| !h.normal)?;
    if hosts.len() == 1 && host.name == "local" {
        return Some(format!("호스트 {}", host.note));
    }
    // A long name must not push out what is said about it.
    let mut name = host.name.clone();
    let long = Line::from(name.as_str()).width() > 16;
    while Line::from(name.as_str()).width() > 15 && long {
        name.pop();
    }
    let more = if long { "…" } else { "" };
    Some(format!("{name}{more} {}", host.note))
}

// Prioritize the largest measured worker on the one-line summary. Preserve
// the stable input order in the scrollable view while readings change.
fn local_memory(ui: &Maedeup, r: Rect, b: &mut Buffer) {
    let mut workers = ui.local.iter().collect::<Vec<_>>();
    workers.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    let mut x = 0;
    let mut rest = String::new();
    for (i, item) in workers.into_iter().enumerate() {
        let remaining = ui.local.len() - i - 1;
        let tail = if remaining == 0 {
            String::new()
        } else {
            format!(" +{remaining} t")
        };
        let value = format!(" {}", measurement(item.bytes));
        let value_width = Line::from(value.as_str()).width() as u16;
        let available = r.width.saturating_sub(x + tail.len() as u16 + value_width);
        let width = Line::from(item.label.as_str()).width();
        if i != 0 && (available == 0 || width > usize::from(available)) {
            break;
        }
        let width = width.min(usize::from(available)) as u16;
        clipped(
            b,
            area(r, x, 0, width, 1),
            0,
            &item.label,
            agent_color(&item.label),
        );
        x += width;
        line(
            b,
            area(r, x, 0, r.width - x, 1),
            0,
            &value,
            if item.bytes.is_some() { WHITE } else { MUTED },
        );
        x += value_width + 2;
        rest = tail;
    }
    row(b, r, 0, Line::from(span(rest, MUTED)).right_aligned());
}
