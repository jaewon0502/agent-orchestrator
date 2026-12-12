//! The fixed summary, decision and bottleneck strips survive a shorter terminal.
//! Details use the remaining rows. Positions and truncation are in terminal cells.
use super::{Maedeup, Source, nuri::Nuri, theme::*};
use ratatui::{buffer::Buffer, layout::Rect, text::Line, widgets::Widget};

pub(super) fn draw(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let data = &ui.board;
    let wide = a.width >= 84;
    let mut heading = brand();
    heading.push_span(span("  ", WHITE));
    heading.push_span(tag(ui.source));
    heading.push_span(span(format!("  {}", data.project), WHITE));
    let state = if data.stopped { "멈춤" } else { &data.status };
    let right = Line::from(vec![
        span(format!("병합 {}  ", data.merged), TEXT),
        span(
            format!("● {state} "),
            if data.stopped { RED } else { MUTED },
        ),
    ]);
    let rw = right.width().min(usize::from(a.width / 2)) as u16;
    bar(b, a, 0, Line::default());
    row(b, area(a, 0, 0, a.width - rw, 1), 0, heading);
    row(b, area(a, a.width - rw, 0, rw, 1), 0, right);
    if ui.source == Source::Offline {
        line(b, a, 3, "  엔진에서 새 상태를 기다리고 있어요.", WHITE);
        line(b, a, 5, "  이전 카드와 결정은 숨겼어요.", MUTED);
        line(b, a, a.height - 1, "  q 종료", TEXT);
        return;
    }

    let hero = if ui.character && a.height >= 20 {
        6
    } else if a.height >= 18 {
        3
    } else {
        2
    };
    let tasks = ui.details && !data.jobs.is_empty();
    let info = if ui.memory && a.height >= 18 { 3 } else { 0 };
    let decide = if data.decisions.is_empty() {
        0
    } else if a.height >= 28 {
        6
    } else {
        4
    };
    let body = area(a, 1, 1, a.width - 2, a.height - 3);
    summary(ui, area(body, 0, 0, body.width, hero), b);
    if decide > 0 {
        decisions(ui, area(body, 0, hero, body.width, decide), b);
    }
    let rest = body.height.saturating_sub(hero + decide + info);
    let rows = area(body, 0, hero + decide, body.width, rest);
    if tasks {
        jobs(ui, rows, b);
    } else if !rows.is_empty() {
        let msg = if data.jobs.is_empty() {
            "진행 중인 카드가 없습니다."
        } else {
            "카드 목록 숨김 · d 펼치기"
        };
        line(b, rows, 0, format!("  {msg}"), MUTED);
        for (i, goal) in data
            .goals
            .iter()
            .take(rest.saturating_sub(1) as usize)
            .enumerate()
        {
            line(b, rows, 1 + i as u16, format!("  {goal}"), TEXT);
        }
    }
    if info > 0 {
        resources(ui, area(body, 0, body.height - info, body.width, info), b);
    }

    let blocker = if data.stopped {
        "전체 멈춤"
    } else {
        data.blockers
            .first()
            .map_or("확인된 병목 없음", String::as_str)
    };
    let color = if data.blockers.is_empty() && !data.stopped {
        TEXT
    } else {
        GOLD
    };
    bar(
        b,
        a,
        a.height - 2,
        Line::from(vec![span("  병목  ", WHITE), span(blocker, color)]),
    );
    let primary = if data.stopped && ui.source == Source::Demo {
        "Enter 재개  "
    } else if !data.decisions.is_empty() {
        "↑↓ 선택  Enter 검토  "
    } else {
        ""
    };
    let mut keys = vec![span(primary, GOLD), span("t 병목  ? 도움  q 종료", TEXT)];
    if wide {
        keys.push(span("  d 상세  m 메모리  n 누리", MUTED));
    }
    if ui.source == Source::Demo && !data.stopped && a.width >= 96 {
        keys.push(span("  ! 멈춤", RED));
    }
    row(b, a, a.height - 1, Line::from(keys));
}

fn summary(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let data = &ui.board;
    let show = ui.character && a.height == 6;
    if show {
        Nuri {
            mood: ui.mood(),
            tick: ui.frame(),
        }
        .render(area(a, 0, 0, 12, 6), b);
    }
    let x = if show { 14 } else { 1 };
    let tracks = if a.width >= 93 && !data.goals.is_empty() && ui.details && a.height >= 3 {
        30
    } else {
        0
    };
    let box_area = area(a, x, 0, a.width - x - tracks, a.height);
    let (message, col) = if data.stopped {
        ("모두 멈췄어요. 결정은 남아 있어요.".to_owned(), RED)
    } else if ui.celebration.is_some() {
        ("병합 완료 · 카드 두 장이 출발했어요.".to_owned(), WHITE)
    } else if data.decisions.is_empty() {
        ("지금 결정할 항목이 없어요.".to_owned(), TEXT)
    } else {
        (
            format!("결정할 항목이 {}건 있어요.", data.decisions.len()),
            GOLD,
        )
    };
    let y = if a.height >= 6 { 1 } else { 0 };
    let label = if ui.character { "누리" } else { "현황" };
    row(
        b,
        box_area,
        y,
        Line::from(vec![span(label, col), span(format!("  {message}"), WHITE)]),
    );
    let count = if data.stopped {
        "멈춘 카드"
    } else {
        "진행 카드"
    };
    line(
        b,
        box_area,
        y + 1,
        format!(
            "{count} {}장  ·  결정 {}건  ·  병목 {}건",
            data.jobs.len(),
            data.decisions.len(),
            data.blockers.len()
        ),
        MUTED,
    );
    if a.height >= 6 {
        let hint = if data.stopped && ui.source == Source::Demo {
            "Enter로 다시 시작할 수 있어요."
        } else if let Some(first) = data.jobs.iter().find(|j| j.issue) {
            row(
                b,
                box_area,
                3,
                Line::from(vec![
                    span("! ", RED),
                    span(format!("{}  {}", first.id, first.detail), TEXT),
                ]),
            );
            ""
        } else {
            "t 키로 자원과 대기 항목을 확인하세요."
        };
        if !hint.is_empty() {
            line(b, box_area, 3, hint, MUTED);
        }
    }
    if tracks > 0 {
        let r = area(a, a.width - tracks, 0, tracks, a.height);
        for (i, g) in data.goals.iter().take(3).enumerate() {
            line(
                b,
                r,
                y + i as u16,
                g.as_str(),
                if i == 0 { WHITE } else { MUTED },
            );
        }
    }
}

fn decisions(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let all = &ui.board.decisions;
    let r = panel(
        b,
        a,
        span(
            format!(" ◆ 당신 차례  {}/{} ", ui.selected + 1, all.len()),
            GOLD,
        ),
        GOLD,
    );
    let item = &all[ui.selected];
    let title = Line::from(vec![
        badge(" 확인 ", GOLD),
        span(format!("  {}", item.title), WHITE),
    ]);
    row(b, area(r, 0, 0, r.width.saturating_sub(10), 1), 0, title);
    row(
        b,
        r,
        0,
        Line::from(span(&item.age[..], GOLD)).right_aligned(),
    );
    let summary = item
        .detail
        .split_inclusive(". ")
        .next()
        .unwrap_or_default()
        .trim_end();
    clipped(b, r, 1, summary, MUTED);
    if r.height > 2 {
        for (i, d) in all
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != ui.selected)
            .take(usize::from(r.height - 2))
            .enumerate()
        {
            let (index, d) = d;
            line(
                b,
                r,
                i as u16 + 2,
                format!(" {}   {}   ·   {}", index + 1, d.title, d.age),
                TEXT,
            );
        }
    }
}

fn jobs(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    if a.is_empty() {
        return;
    }
    let jobs = &ui.board.jobs;
    let total = jobs.len();
    let inner = if a.height >= 5 {
        let visible = usize::from(a.height - 3);
        let start = ui.job_offset;
        panel(
            b,
            a,
            span(
                format!(
                    " 카드 {}–{} / {}  ·  문제 카드 우선 ",
                    start + 1,
                    total.min(start + visible),
                    total
                ),
                TEXT,
            ),
            EDGE,
        )
    } else {
        a
    };
    let w = inner.width;
    let timeline = if w >= 87 {
        35
    } else if w >= 63 {
        21
    } else {
        0
    };
    let title = (w - 12 - timeline) / 2;
    let flow = 12 + title;
    let start = if inner.height > 1 {
        line(b, inner, 0, "카드    AI  작업", MUTED);
        let head = if timeline == 35 {
            "계획 수락 구현 검사 증거 판정 병합"
        } else {
            "계 수 구 검 증 판 병"
        };
        if timeline > 0 {
            line(b, area(inner, flow, 0, timeline, 1), 0, head, MUTED);
        }
        line(
            b,
            area(inner, flow + timeline, 0, w, 1),
            0,
            "현재 상태",
            MUTED,
        );
        1
    } else {
        0
    };
    let shown = usize::from(inner.height - start);
    let offset = ui.job_offset;
    for (i, j) in jobs.iter().skip(offset).take(shown).enumerate() {
        let y = i as u16 + start;
        let paint =
            |b: &mut Buffer, x, width, s: &str, c| clipped(b, area(inner, x, y, width, 1), 0, s, c);
        paint(b, 0, 7, &j.id, MUTED);
        let color = agent_color(&j.agent);
        paint(b, 8, 3, &j.agent, color);
        paint(b, 12, title - 1, &j.title, TEXT);
        if timeline > 0 && j.stage < 7 {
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
        paint(b, flow + timeline, w, detail, tint);
    }
}

fn resources(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let data = &ui.board.resources;
    let demo = ui.source == Source::Demo;
    let heading = if demo {
        " 에이전트 메모리 · GiB · 예시 "
    } else {
        " 호스트 메모리 · 에이전트별 사용량 미제공 "
    };
    let r = panel(b, a, span(heading, TEXT), EDGE);
    let Some(first) = data.first() else {
        line(b, r, 0, "측정값 없음", MUTED);
        return;
    };
    if !demo {
        line(
            b,
            r,
            0,
            format!(
                "{}  {}   ·  t 호스트 {}곳 보기",
                first.name,
                first.note,
                data.len()
            ),
            TEXT,
        );
        return;
    }
    let width = r.width / data.len() as u16;
    for (i, res) in data.iter().enumerate() {
        let c = agent_color(&res.name);
        let x = i as u16 * width;
        if let Some(v) = res.used_gib {
            let mut label = Line::from(vec![
                span(format!("{} ", res.name), c),
                span(format!("{v:.1} "), WHITE),
            ]);
            if width >= 13 {
                let slots = usize::from(width - 9);
                let fill = ((v / 2.5) * slots as f64).round() as usize;
                label.push_span(span("▰".repeat(fill), c));
                label.push_span(span("▱".repeat(slots.saturating_sub(fill)), EDGE));
            }
            row(b, area(r, x, 0, width, 1), 0, label);
        }
    }
}
