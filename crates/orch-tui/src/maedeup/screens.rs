//! Welcome, inspect, bottleneck and keyboard overlays.
use super::{
    Maedeup, Page, Source, mapping,
    nuri::{Mood, Nuri},
    review,
    theme::*,
};
use crate::{i18n::ScreenText as T, interaction::terminal::select_bypass};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};

pub(super) fn draw(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    if ui.page == Page::Welcome {
        return welcome(ui, a, b);
    }
    let title = match ui.page {
        Page::Review => T::ReviewPage.text(ui.locale),
        Page::Bottlenecks => T::BlockersPage.text(ui.locale),
        Page::Guide if ui.choices.is_some() => T::CmdHelp.text(ui.locale),
        Page::Guide => "조작법",
        Page::NewGoal => "목표 맡기기",
        Page::Exit => "화면 종료",
        _ => return,
    };
    let w = a.width.min(100);
    let h = a.height.min(match ui.page {
        Page::Exit => 9,
        Page::NewGoal => 13,
        Page::Guide if ui.choices.is_none() => 26,
        _ => 36,
    });
    let frame = area(a, (a.width - w) / 2, (a.height - h) / 2, w, h);
    let head = Line::from(vec![
        span("  orch   /   ", MUTED),
        span(title, WHITE),
        span("   ", TEXT),
        ui.source_tag(),
    ]);
    bar(b, frame, 0, head);
    let r = area(frame, 2, 2, w - 4, h - 4);
    let footer = match ui.page {
        Page::Review => review::decision(ui, r, b),
        Page::NewGoal => goal(ui, r, b),
        Page::Bottlenecks => review::bottlenecks(ui, r, b),
        Page::Guide if ui.choices.is_some() => help(ui, r, b),
        Page::Guide => guide(ui, r, b),
        Page::Exit => {
            let info = if ui.source == Source::Demo {
                "종료하면 시연의 작업 기록은 사라져요."
            } else {
                "보기 화면만 닫습니다. 엔진은 그대로 둡니다."
            };
            line(b, r, 0, "매듭 화면을 닫을까요?", WHITE);
            line(b, r, 2, info, MUTED);
            "Enter 종료    Esc 돌아가기"
        }
        _ => return,
    };
    bar(b, frame, h - 1, Line::from(span(footer, TEXT)).centered());
}

fn welcome(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let mut first = brand();
    first.push_span(span("   /   매듭    ", WHITE));
    first.push_span(ui.source_tag());
    bar(b, a, 0, first);
    let size = if a.height >= 34 && a.width >= 88 {
        24
    } else if a.height >= 23 && a.width >= 64 {
        15
    } else {
        6
    };
    let w = match size {
        24 => 44,
        15 => 28,
        _ => 12,
    };
    let x = (a.width - w) / 2;
    let y = a.height.saturating_sub(size + 6) / 2 + 1;
    let center = y + size / 2;
    if ui.prefs.character {
        Nuri {
            mood: Mood::Working,
            tick: ui.frame(),
        }
        .render(area(a, x, y, w, size), b);
    }
    let title = y + size;
    if ui.prefs.character {
        let start = (x - 16).min(10);
        let length = x - start - 9;
        for (i, (name, c)) in [("Claude", CLAUDE), ("Codex", CODEX), ("Gemini", GEMINI)]
            .iter()
            .enumerate()
        {
            let delta = (size / 3).max(2);
            let head = center - delta + i as u16 * delta;
            line(b, area(a, start, head, 8, 1), 0, *name, *c);
            for step in 0..length {
                let transition =
                    (i32::from(center) - i32::from(head)) * i32::from(step) / i32::from(length);
                let pos = (i32::from(head) + transition / 2) as u16;
                let bright = ui.frame() % (length as u64) == u64::from(step);
                let cell = &mut b[(a.x + start + 8 + step, a.y + pos)];
                cell.set_symbol(if bright { "▪" } else { "─" }).set_fg(*c);
            }
        }
        row(
            b,
            area(a, x + w + 1, center, x - 1, 1),
            0,
            Line::from(vec![
                span("─".repeat(length as usize), MUTED),
                badge(" main ", WHITE),
            ]),
        );
    } else {
        row(b, a, center, brand().centered());
    }
    row(
        b,
        a,
        title,
        Line::from(span("매듭   /   orch", WHITE)).centered(),
    );
    row(
        b,
        a,
        title + 1,
        Line::from(span("여럿이 같이 만들고, 한 줄로 합칩니다", MUTED)).centered(),
    );
    row(
        b,
        a,
        title + 3,
        Line::from(vec![
            badge(" Enter ", GOLD),
            span("  시작   o 설정   ? 도움   q 종료", TEXT),
        ])
        .centered(),
    );
}

fn goal(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    line(b, r, 0, "무엇을 만들까요?", GOLD);
    let form = panel(
        b,
        area(r, 0, 1, r.width, r.height - 3),
        span(" 새 목표 ", TEXT),
        EDGE,
    );
    let text = if ui.goal.is_empty() {
        "예시  반복 일정에서 공휴일 건너뛰기".into()
    } else {
        format!("{}▏", ui.goal)
    };
    let p = Paragraph::new(span(text, if ui.goal.is_empty() { MUTED } else { WHITE }))
        .wrap(Wrap { trim: false });
    let skip = p
        .line_count(form.width)
        .saturating_sub(form.height as usize);
    p.scroll((skip as u16, 0)).render(form, b);
    line(
        b,
        r,
        r.height - 1,
        "시연 전용 · 작업자를 실행하지 않습니다.",
        MUTED,
    );
    "Enter 목표 추가    Esc 취소"
}

/// Every key of the operating screen that works on the home, and how to drag over text while the
/// mouse is on (§26.11, §26.13).
fn help(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    let l = ui.locale;
    let how = mapping::word(l, select_bypass());
    let bypass = T::HelpBypass.fill(l, &[("how", &how)]);
    let mut lines: Vec<Line> = [
        ("↑ ↓ 1–9", T::HelpPick),
        ("Enter", T::HelpEnter),
        ("Tab", T::HelpTab),
        ("x c d r", T::HelpRow),
        ("/", T::CmdInput),
        ("g", T::CmdGoals),
        ("!", T::HelpStopAll),
        ("s", T::HelpStop),
        ("p", T::CmdPause),
        ("u", T::CmdUndo),
        ("b", T::CmdSummaries),
        ("e", T::CmdEvents),
        ("w", T::CmdMakeup),
        ("t", T::BlockersPage),
        ("h", T::HelpMemory),
        ("o", T::CmdSettings),
        ("Space", T::HelpMotion),
        ("PgUp PgDn", T::HelpPages),
        ("r", T::HelpLog),
        ("Ctrl+P", T::Palette),
        ("Ctrl+T", T::CmdMouse),
        ("Ctrl+E", T::HelpEdit),
        ("Ctrl+C", T::HelpCtrlC),
        ("q Ctrl+Q", T::HelpLeave),
        ("Esc", T::HelpBack),
    ]
    .into_iter()
    .map(|(key, does)| {
        let key = format!("{key:<11}");
        Line::from(vec![span(key, GOLD), span(does.text(l), TEXT)])
    })
    .collect();
    lines.push(Line::from(span(bypass, TEXT)));
    review::body(ui, &ui.help, r, b, lines, false);
    T::KeysHelp.text(l)
}

fn guide(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    let keys = [
        ("o", "화면 설정 · 카드, 메모리, 누리 표시 전환"),
        ("↑ ↓", "홈 선택 · 검토와 병목 스크롤"),
        ("← →", "검토 중 이전 결정과 다음 결정"),
        ("PgUp PgDn", "카드 목록 · 긴 설명 이동"),
        ("Enter", "시작 · 검토 · 시연 승인 또는 재개"),
        ("t / Space", "자원과 병목 · 움직임 전환"),
        ("q / Ctrl+C", "종료 확인 · 바로 종료"),
        ("x / d", "시연 검토에서 보류 전환 · 변경 내역"),
        ("/  !  r", "시연 목표 추가 · 멈춤 · 초기화"),
    ];
    let demo = ui.source == Source::Demo;
    let spacing = if r.height >= 20 { 2 } else { 1 };
    for (i, (key, label)) in keys.iter().take(if demo { 9 } else { 7 }).enumerate() {
        let y = i as u16 * spacing;
        line(b, r, y, *key, GOLD);
        let label = if !demo && *key == "Enter" {
            "시작 · 검토 (읽기 전용)"
        } else {
            label
        };
        clipped(b, area(r, 12, 0, r.width, r.height), y, label, TEXT);
    }
    "Esc 돌아가기"
}
