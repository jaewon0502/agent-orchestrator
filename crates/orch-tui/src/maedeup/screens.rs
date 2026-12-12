//! Welcome, inspect, bottleneck and keyboard overlays.
use super::{
    Maedeup, Page, Source,
    nuri::{Mood, Nuri},
    theme::*,
};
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
        Page::Review => "결정 검토",
        Page::Bottlenecks => "자원과 병목",
        Page::Guide => "조작법",
        Page::Exit => "화면 종료",
        _ => return,
    };
    let w = a.width.min(100);
    let h = a.height.min(if ui.page == Page::Exit { 9 } else { 26 });
    let frame = area(a, (a.width - w) / 2, (a.height - h) / 2, w, h);
    let head = Line::from(vec![
        span("  orch   /   ", MUTED),
        span(title, WHITE),
        span("   ", TEXT),
        tag(ui.source),
    ]);
    bar(b, frame, 0, head);
    let r = area(frame, 2, 2, w - 4, h - 4);
    let footer = match ui.page {
        Page::Review => review(ui, r, b),
        Page::Bottlenecks => bottlenecks(ui, r, b),
        Page::Guide => guide(ui, r, b),
        Page::Exit => {
            let info = if ui.source == Source::Demo {
                "종료하면 시연 중에 바꾼 값은 사라져요."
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
    first.push_span(tag(ui.source));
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
    let y = (a.height - size - 6) / 2 + 1;
    let center = y + size / 2;
    if ui.character {
        Nuri {
            mood: Mood::Working,
            tick: ui.frame(),
        }
        .render(area(a, x, y, w, size), b);
    }
    let title = y + size;
    if ui.character {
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
            span("  시작하기    ?  조작법    q  종료", TEXT),
        ])
        .centered(),
    );
}

fn review(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    let item = &ui.board.decisions[ui.selected];
    line(
        b,
        r,
        0,
        format!(
            "◆  결정 {}/{}   ·   {} 대기",
            ui.selected + 1,
            ui.board.decisions.len(),
            item.age
        ),
        GOLD,
    );
    line(b, r, 2, item.title.as_str(), WHITE);
    Paragraph::new(item.detail.as_str())
        .wrap(Wrap { trim: true })
        .render(area(r, 0, 4, r.width, r.height - 7), b);
    if ui.source == Source::Demo {
        line(
            b,
            r,
            r.height - 2,
            "시연 전용 · 실제 저장소는 변경되지 않아요.",
            MUTED,
        );
        "↑↓ 이동    Enter 시연 승인    x 보류    Esc 홈"
    } else {
        line(
            b,
            r,
            r.height - 2,
            "읽기 전용 · 엔진에 명령을 보내지 않습니다.",
            MUTED,
        );
        "↑↓ 이동    Esc 홈"
    }
}

fn bottlenecks(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    let data = &ui.board;
    let blocker_count = data.blockers.len();
    let total = blocker_count + data.resources.len();
    let offset = ui.blocker_offset.min(total.saturating_sub(1));
    let heading = if ui.source == Source::Demo {
        "에이전트별 사용량 · 예시"
    } else {
        "호스트별 여유 메모리"
    };
    line(
        b,
        r,
        0,
        format!("대기 원인 {blocker_count}건  /  {heading}"),
        WHITE,
    );
    if total == 0 {
        line(b, r, 2, "표시할 대기 원인이나 측정값이 없어요.", MUTED);
    }
    let mut y = 2;
    for i in offset..total {
        if y + 2 >= r.height {
            break;
        }
        let (text, color) = if i < blocker_count {
            (
                format!("◆ {}  {}", i + 1, data.blockers[i]),
                if i == 0 { GOLD } else { TEXT },
            )
        } else {
            let res = &data.resources[i - blocker_count];
            let amount = res
                .used_gib
                .map(|v| format!("{v:.1} GiB   "))
                .unwrap_or_default();
            (
                format!("{}   {amount}{}", res.name, res.note),
                agent_color(&res.name),
            )
        };
        let used = if Line::from(text.as_str()).width() > usize::from(r.width) {
            2
        } else {
            1
        };
        let p = Paragraph::new(span(text, color)).wrap(Wrap { trim: true });
        p.render(area(r, 0, y, r.width, used), b);
        y += used + 1;
    }
    if ui.source == Source::Demo && r.height >= 20 {
        line(
            b,
            r,
            r.height - 1,
            "메모리 16 GiB  ·  사용 10.4  ·  여유 5.6  ·  예약 3.2",
            MUTED,
        );
    }
    "↑↓ 스크롤    t / Esc 홈"
}

fn guide(ui: &Maedeup, r: Rect, b: &mut Buffer) -> &'static str {
    let demo = ui.source == Source::Demo;
    let keys = [
        (
            "Enter",
            if demo {
                "시작 · 검토 · 시연 승인 · 재개"
            } else {
                "시작 · 검토"
            },
        ),
        ("↑ ↓", "결정 선택 · 병목 목록 스크롤"),
        ("PgUp PgDn", "카드 목록 스크롤"),
        ("d / m", "카드와 목표 / 메모리 켜기·끄기"),
        ("n / Space", "누리 / 애니메이션 켜기·끄기"),
        ("t", "자원과 병목"),
        ("q / Ctrl+C", "종료 확인 / 바로 종료"),
        ("! / r", "시연 정지 / 시연 초기화"),
    ];
    let spacing = if r.height >= 16 { 2 } else { 1 };
    for (i, (key, label)) in keys.iter().take(if demo { 8 } else { 7 }).enumerate() {
        let y = i as u16 * spacing;
        line(b, r, y, *key, GOLD);
        line(b, area(r, 13, 0, r.width, r.height), y, *label, TEXT);
    }
    "Esc 돌아가기"
}
