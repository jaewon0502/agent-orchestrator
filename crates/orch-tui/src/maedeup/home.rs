//! Responsive home. Allocate space for decisions and status before optional rows.
use super::{
    Goal, Hit, Maedeup, Source, View, layout::Layout, metrics, nuri::Nuri, review::measurement,
    theme::*,
};
use crate::i18n::ScreenText as T;
use orch_contract::Locale;
use ratatui::{buffer::Buffer, layout::Rect, style::Style, text::Line, widgets::Widget};
use std::iter::once;

pub(super) fn draw(ui: &Maedeup, outer: Rect, b: &mut Buffer) {
    let data = &ui.board;
    let l = ui.locale;
    let p = ui.prefs;
    let width = outer.width.min(148);
    let a = area(outer, (outer.width - width) / 2, 0, width, outer.height);
    let mut heading = brand();
    heading.push_span(span("  ", WHITE));
    heading.push_span(ui.source_tag());
    let state = if data.stopped && ui.source == Source::Demo {
        T::HomeHalted.text(l)
    } else {
        &data.status
    };
    let engine = format!("{} ", T::HomeEngine.fill(l, &[("state", state)]));
    let merged = T::HomeMerged.fill(l, &[("n", &data.merged.to_string())]);
    let mut right = if ui.source == Source::Offline {
        Line::default()
    } else {
        Line::from(vec![
            span(format!("{merged}  "), TEXT),
            span(engine.clone(), if data.stopped { RED } else { MUTED }),
        ])
    };
    if right.width() + heading.width() + 8 > usize::from(a.width) {
        right = Line::from(span(engine, if data.stopped { RED } else { MUTED }));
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
        let text = |text: T| format!("  {}", text.text(l));
        line(b, a, 3, text(T::HomeOffline), WHITE);
        line(b, a, 5, text(T::HomeHidden), MUTED);
        if p.memory && !ui.local.is_empty() {
            let most = if ui.memory_unfolded() { 3 } else { 1 };
            let rows = a.height.saturating_sub(8).min(most);
            if rows > 0 {
                resources(ui, area(a, 1, 7, a.width - 2, rows), b);
            }
        }
        line(b, a, a.height - 1, text(T::HomeKeysOffline), TEXT);
        return;
    }

    let bottom = 1 + u16::from(p.blockers || data.stopped);
    let count = data.decisions.len();
    let plan = Layout::home(ui, a.height);
    if let Some(facts) = &data.facts {
        let r = area(a, 1, 1, a.width - 2, plan.facts);
        if plan.facts > 0 {
            row(b, r, 0, facts.badges(l, r.width, ui.logins));
        }
        if plan.facts > 1 {
            clipped(b, r, 1, &facts.makeup(r.width), MUTED);
        }
    }
    let top = 1 + plan.facts + plan.banners;
    let body = area(a, 1, top, a.width - 2, a.height - top - bottom);
    for (i, banner) in ui.banners().take(plan.banners.into()).enumerate() {
        let r = area(a, 1, 1 + plan.facts + i as u16, a.width - 2, 1);
        if banner.asks {
            ui.named.borrow_mut().push("y");
        }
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
            "현재 표시할 실행·대기 카드가 없습니다."
        } else if data.jobs.is_empty() {
            T::HomeNoCards.text(l)
        } else {
            T::HomeCardsOff.text(l)
        };
        line(b, rows, rows.height - 1, format!("  {msg}"), MUTED);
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
            T::HomeStopped.text(l)
        } else {
            data.blockers
                .first()
                .map_or(T::NoBlocker.text(l), String::as_str)
        };
        let title = Line::from(span(format!("  {}", T::Blockers.text(l)), WHITE));
        let x = title.width() as u16 + 2;
        bar(b, r, 0, title);
        let decision = T::DecisionNo.text(l).split('{').next();
        let decision = format!(" · {}", decision.unwrap_or_default());
        let text = if a.width < 64 && ui.source == Source::Snapshot {
            label.split_once(&decision).map_or(label, |(why, _)| why)
        } else if a.width < 64 && ui.can_review_blocker() {
            "결정 18분 · C0045 → 대기 2장"
        } else if a.width < 86 && !data.stopped && ui.can_review_blocker() {
            "C0045 결정 대기 18분 · C0049와 C0050 대기"
        } else {
            label
        };
        clipped(
            b,
            area(r, x, 0, a.width.saturating_sub(x + 7), 1),
            0,
            text,
            if data.blockers.is_empty() && !data.stopped {
                TEXT
            } else {
                GOLD
            },
        );
        if !ui.behind.get() {
            let see = area(r, a.width - 6, 0, 6, 1);
            line(b, see, 0, T::SeeKey.text(l), MUTED);
        }
    }
    let pages = if ui.job_offset == 0 {
        "PgDn"
    } else if ui.job_offset >= usize::from(ui.view.get().max_scroll) {
        "PgUp"
    } else {
        "PgUp/Dn"
    };
    let pages = T::HomeCardsKey.fill(l, &[("key", pages)]);
    let turns = tasks && ui.view.get().max_scroll > 0;
    if !ui.behind.get() {
        key_bar(ui, a, b, turns.then_some(&pages));
    }
}

/// The bottom row: what acts on the selection, then the other keys that fit. The way to the list
/// of all keys and the way out always have room.
fn key_bar(ui: &Maedeup, a: Rect, b: &mut Buffer, pages: Option<&str>) {
    let l = ui.locale;
    let width = |text: &str| Line::from(text).width();
    let size = usize::from(a.width);
    let demo = ui.source == Source::Demo;
    let narrow = a.width < 64 && pages.is_some();
    let gap = if narrow { " " } else { "  " };
    let [help, quit] = if narrow {
        ["?", "q"]
    } else {
        [T::KeyHelp.text(l), T::KeyQuit.text(l)]
    };
    let free = size.saturating_sub(width(help) + width(quit) + 2 * gap.len());
    let mut keys = Line::default();
    if ui.board.stopped && demo {
        keys.push_span(span(format!("Enter 재개{gap}"), GOLD));
    } else if !ui.board.decisions.is_empty() || ui.cards_focused() {
        ui.named.borrow_mut().push("enter");
        let enter = ui.enter_does();
        let rest = ui.row_keys.iter().filter(|(key, _)| !ui.names(key));
        let rest: usize = rest.map(|(_, does)| width(does) + 3).sum();
        let mut text = format!("{}  {enter}  ", T::HomeSelect.text(l));
        if narrow || width(&text) + rest > free {
            text = format!("↑↓ {enter} ");
        }
        // What else acts on the row, unless the lines of the row name it.
        let rest = ui.name_keys(free.saturating_sub(width(&text)));
        if !rest.is_empty() {
            text.push_str(&format!("{rest}{gap}"));
        }
        keys.push_span(span(text, GOLD));
    }
    // In the order they are drawn, each with its turn to get room.
    let mut others = Vec::new();
    others.extend(pages.map(|pages| (pages, WHITE, 1)));
    // The search for a command leads to every other key, and `t` also stands in the row above.
    let quick = ui.quick_keys.iter().rev().zip([3, 5, 6, 7, 8]).rev();
    others.extend(quick.map(|(key, turn)| (*key, TEXT, turn)));
    others.push((T::KeySettings.text(l), WHITE, 2));
    others.push((T::KeyBlockers.text(l), TEXT, 4));
    others.push((help, TEXT, 0));
    others.push((quit, TEXT, 0));
    if demo && !ui.board.stopped {
        others.push(("/ 맡기기", CODEX, 5));
        others.push(("! 멈춤", RED, 6));
    }
    let mut free = size.saturating_sub(keys.width());
    let mut fit: Vec<usize> = (0..others.len()).collect();
    fit.sort_by_key(|&i| others[i].2);
    fit.retain(|&i| {
        let need = width(others[i].0);
        let fits = need <= free;
        if fits {
            free = free.saturating_sub(need + gap.len());
        }
        fits
    });
    fit.sort_unstable();
    for (key, color, _) in fit.into_iter().map(|i| others[i]) {
        keys.push_span(span(format!("{key}{gap}"), color));
    }
    row(b, a, a.height - 1, keys);
}

// Give the selected decision the space released by the card table. Avoid
// projecting the action itself: it still requires the full review page.
fn focused(ui: &Maedeup, a: Rect, b: &mut Buffer, room: usize) {
    let l = ui.locale;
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
            span(format!(" {} ", T::HomeChosen.text(l)), TEXT),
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
                    name if name == T::FieldRisk.text(l) => RED,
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
            &format!("{}   {}{}", i + 1, held_mark(ui, item), item.title),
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

fn held_mark(ui: &Maedeup, item: &super::Decision) -> String {
    if item.deferred {
        format!("{} ", T::HeldMark.text(ui.locale))
    } else {
        String::new()
    }
}

/// `pipe`: where the cards of the goal are, if it belongs in this row.
fn goal(l: Locale, b: &mut Buffer, r: Rect, goal: &Goal, pipe: &[String]) {
    // One state fits: what stopped the goal, else what it waits for, else its stage. The count
    // already tells a goal that simply runs.
    let state = goal.states.get(1).or(goal.states.first());
    let state = state.filter(|s| **s != T::CardRunning.text(l));
    let mut count = match state {
        // Without a plan there is nothing to count yet.
        Some(state) if goal.total == 0 => state.to_string(),
        Some(state) => format!("{state} {}/{}", goal.merged, goal.total),
        None => format!("{}/{}", goal.merged, goal.total),
    };
    if let Some(step) = goal.step.as_ref().filter(|_| r.width >= 44) {
        let [n, total] = [goal.merged, goal.total].map(|n| n.to_string());
        let values = [("step", step.as_str()), ("n", &n), ("total", &total)];
        let both = T::HomeProgress.fill(l, &values);
        count = state.map_or(both.clone(), |state| format!("{state} · {both}"));
    }
    let width = |text: &str| Line::from(text).width();
    if let Some(left) = &goal.left
        && width(&count) + width(left) + 24 <= usize::from(r.width)
    {
        count = format!("{count} · {left}");
    }
    let n = width(&count) as u16;
    // What kind of work it is, and what holds for this goal alone, come before the progress bar.
    // They leave the title its first words, and one that does not fit is left out whole. A narrow
    // column belongs to the title: without it nobody can tell the goals apart.
    let room = r.width.saturating_sub(n + 1);
    let title = if r.width >= 36 { 11 } else { 18 };
    let most = usize::from(room.saturating_sub(title));
    let flags = goal
        .flags
        .iter()
        .map(|(text, color)| (text.as_str(), *color));
    let pipe = pipe.iter().find(|pipe| width(pipe) <= most);
    let mut chips = Line::default();
    chips.extend(pipe.map(|pipe| span(pipe.as_str(), TEXT)));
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
    // A bar would vouch for a count that cannot be right; the engine's own numbers stay.
    let sane = goal.total > 0 && (0..=goal.total).contains(&goal.merged);
    let wide = room >= taken + 25 && sane && state.is_none();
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
    let l = ui.locale;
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
        a.width / 2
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
        (T::HomeStopped.text(l).into(), RED)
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
        (T::HomeNoDecision.text(l).into(), TEXT)
    } else if choices == 0 {
        (T::HomeOnlyView.fill(l, &[("n", &count.to_string())]), TEXT)
    } else if choices < count {
        let [n, others] = [choices, count - choices].map(|n| n.to_string());
        let text = T::HomeMixed.fill(l, &[("n", &n), ("others", &others)]);
        (text, GOLD)
    } else if r.width >= 44 {
        (T::HomeDecisions.fill(l, &[("n", &count.to_string())]), GOLD)
    } else {
        (
            T::HomeDecisionsShort.fill(l, &[("n", &count.to_string())]),
            GOLD,
        )
    };
    let name = if ui.prefs.character {
        T::HomeNuri.text(l)
    } else {
        T::HomeNow.text(l)
    };
    let name = span(format!("{name}  "), c);
    row(b, r, y, Line::from(vec![name, span(state, WHITE)]));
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
        let text = if r.width < 38 {
            T::HomeCountsShort
        } else {
            T::HomeCounts
        };
        let (n, cards) = (running.to_string(), cards.to_string());
        text.fill(l, &[("n", &n), ("cards", &cards)])
    } else if data.stopped {
        format!("멈춘 카드 {cards}장")
    } else {
        format!("작업 중 {cards}장")
    };
    if ui.prefs.blockers {
        let n = data.blockers.len().to_string();
        summary.push_str(&format!(" · {}", T::HomeBlockers.fill(l, &[("n", &n)])));
    }
    clipped(b, r, y + 1, &summary, MUTED);
    if show {
        // What Enter does to the selected row at once, when it does not only show it.
        let enter = ui.enter_does();
        let shows = [T::RowRead, T::RowOpen].map(|does| format!("Enter {}", does.text(l)));
        let looks = enter == T::HomeReview.text(l) || shows.iter().any(|does| does == enter);
        let row = ui.source == Source::Snapshot && !ui.cards_focused();
        // Without the right to act, Enter only says that it is missing, and the hint says so before.
        let starts = (row && !looks).then(|| match ui.refused {
            false => T::CueStarts.fill(l, &[("enter", enter)]),
            true => T::CueNoRights.text(l).into(),
        });
        let cue = if data.stopped {
            T::CueStopped.text(l)
        } else if let Some(d) = data.decisions.get(ui.selected) {
            if d.deferred {
                "보류 중 · Enter로 다시 검토하세요."
            } else if d.preview_merge {
                if r.width >= 43 {
                    "승인하면 대기 중인 두 작업이 시작돼요."
                } else {
                    "승인 후 두 작업이 시작돼요."
                }
            } else if let Some(starts) = &starts {
                starts
            } else if d.fyi && ui.source == Source::Snapshot {
                T::CueNote.text(l)
            } else if ui.source == Source::Snapshot {
                T::CueReason.text(l)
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
            T::CueNone.text(l)
        } else {
            T::CueBlocked.text(l)
        };
        clipped(b, r, 3, cue, TEXT);
    }
    if tracks > 0 {
        let r = area(a, a.width - tracks + 1, y, tracks - 2, a.height);
        let shown = data.goals.len().min(usize::from(r.height.min(3)));
        // The rows that no goal needs, each for the cards of one.
        let mut spare = usize::from(r.height) - shown;
        let mut at = 0;
        for g in &data.goals[..shown] {
            let below = spare > 0 && !g.pipe.is_empty();
            let inline = if below { &[][..] } else { &g.pipe };
            goal(l, b, area(r, 0, at, r.width, 1), g, inline);
            at += 1;
            if below {
                let r = area(r, 2, at, r.width, 1);
                let fits = |pipe: &&String| Line::from(pipe.as_str()).width() <= r.width.into();
                let pipe = g.pipe.iter().find(fits).unwrap_or(&g.pipe[1]);
                clipped(b, r, 0, pipe, MUTED);
                at += 1;
                spare -= 1;
            }
        }
    } else if goals && a.height >= 3 {
        let g = &data.goals[0];
        goal(l, b, area(r, 0, r.height - 1, r.width, 1), g, &g.pipe);
    }
}

/// Which of the other rows the list shows below the selected one, as places among the others.
fn beside(ui: &Maedeup, room: usize) -> std::ops::Range<usize> {
    let others = ui.board.decisions.len() - 1;
    let start = ui.selected.min(others.saturating_sub(room));
    start..(start + room).min(others)
}

fn decisions(ui: &Maedeup, a: Rect, b: &mut Buffer) {
    let l = ui.locale;
    let all = &ui.board.decisions;
    let item = &all[ui.selected];
    let (turn, tone) = if item.fyi {
        (T::Fyi.text(l), EDGE)
    } else if ui.can_choose(item) {
        (T::HomeYourTurn.text(l), GOLD)
    } else {
        (T::HomeReadOnly.text(l), EDGE)
    };
    let asks = ui.board.asks();
    let mut title = format!(" {turn}  {}/{} ", ui.selected + 1, all.len());
    if asks > 0 && asks < all.len() {
        // The two groups share one numbering (§26.4).
        let [n, notes] = [asks, all.len() - asks].map(|n| n.to_string());
        let counted = T::HomeCounted.fill(l, &[("n", &n), ("notes", &notes)]);
        title.push_str(&format!("· {counted} "));
    }
    let r = panel(b, a, span(title, tone), tone);
    let badge_text = if item.fyi {
        T::MarkFyi.text(l)
    } else if item.deferred {
        T::CardHeld.text(l)
    } else if !ui.can_choose(item) {
        T::RowRead.text(l)
    } else if r.width < 58 {
        "◆"
    } else {
        T::MarkAsk.text(l)
    };
    let mark = chip(badge_text, GOLD);
    let x = mark.width() as u16 + 1;
    let age_width = (Line::from(item.age.as_str()).width() as u16 + 1).min(14);
    if !ui.cards_focused() {
        b.set_style(
            area(r, 0, 0, r.width, r.height.min(3)),
            Style::new().bg(SELECTED),
        );
    }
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
        let hint = if r.width < 73 || ui.cards_focused() || ui.behind.get() {
            String::new()
        } else if !ui.row_keys.is_empty() {
            ui.name_keys(usize::from(r.width / 2 - 2))
        } else if ui.board.stopped && ui.source == Source::Demo {
            "Enter 재개".into()
        } else if item.deferred {
            "Enter 보류 검토".into()
        } else {
            T::HomeReview.text(l).into()
        };
        let w = if r.width >= 73 {
            (Line::from(hint.as_str()).width() as u16 + 2).clamp(17, r.width / 2)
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
        let title = format!(" {}   {}{}", index + 1, held_mark(ui, d), d.title);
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
    let l = ui.locale;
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
        let places = [start + 1, total.min(start + visible), total].map(|n| n.to_string());
        let [from, to, all] = &places;
        let title = if ui.source == Source::Demo {
            format!("카드 {from}–{to} / {all}  ·  결정 대기 별도")
        } else {
            T::HomeCards.fill(l, &[("from", from), ("to", to), ("all", all)])
        };
        panel(b, a, span(format!(" {title} "), TEXT), EDGE)
    } else {
        a
    };
    let keys = span(format!(" {} ", ui.card_keys), WHITE);
    let free = usize::from(a.width).saturating_sub(40);
    if framed && !ui.card_keys.is_empty() && keys.width() <= free && !ui.behind.get() {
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
        T::HomeState.text(l).to_owned()
    };
    line(b, inner, 0, T::HomeColumns.text(l), MUTED);
    if timeline > 0 {
        line(
            b,
            area(inner, flow, 0, timeline, 1),
            0,
            if timeline == 35 {
                T::HomeSteps.text(l)
            } else {
                T::HomeStep.text(l)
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
            Line::from(span(T::Memory.text(l), MUTED)).right_aligned(),
        );
    }
    if legend {
        let marks = if timeline == 35 {
            T::HomeLegend.text(l)
        } else {
            T::HomeAgents.text(l)
        };
        let mut key = Line::from(vec![span(format!("{marks}     "), MUTED)]);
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
            .push((area(inner, 0, y, w, 1), Hit::Card(j.key())));
        let paint =
            |b: &mut Buffer, x, width, s: &str, c| clipped(b, area(inner, x, y, width, 1), 0, s, c);
        let picked = focused && ui.card.as_ref().is_some_and(|key| j.is(key));
        if picked {
            b.set_style(area(inner, 0, y, w, 1), Style::new().bg(SELECTED));
        }
        if j.issue {
            // In place of the frame, or in the margin of the home without one.
            let x = if framed { a.x } else { a.x - 1 };
            line(b, Rect::new(x, inner.y + y, 1, 1), 0, "┃", RED);
        }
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
            let mut steps = T::HomeSteps.text(l).split_whitespace();
            let stage = steps.nth(j.stage).unwrap_or_default();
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
            (T::HomeHalted.text(l), MUTED)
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
    let l = ui.locale;
    let demo = ui.source == Source::Demo;
    let local = !ui.local.is_empty();
    let measured = ui.local.iter().filter(|item| item.bytes.is_some()).count();
    let host = local.then(|| unsure_host(ui)).flatten();
    let header = if let Some(host) = &host {
        let [n, all] = [measured, ui.local.len()].map(|n| n.to_string());
        let readings = if measured == 0 {
            T::MemNotRead.text(l).to_owned()
        } else {
            T::MemRead.fill(l, &[("n", &n), ("all", &all)])
        };
        let mut values = vec![("host", host.as_str()), ("readings", &readings)];
        let short = T::MemUnsureShort.fill(l, &values);
        values.push(("metric", metrics::metric(l)));
        let full = T::MemUnsure.fill(l, &values);
        // The frame and the space on both sides.
        if Line::from(full.as_str()).width() + 4 <= usize::from(a.width) {
            full
        } else {
            short
        }
    } else if local {
        if measured == 0 {
            T::MemNone.text(l).into()
        } else {
            let [n, all] = [measured, ui.local.len()].map(|n| n.to_string());
            let metric = metrics::metric(l);
            T::MemMeasured.fill(l, &[("metric", metric), ("n", &n), ("all", &all)])
        }
    } else if demo {
        if a.width >= 74 {
            "에이전트 메모리 · GiB · 예시 · 최댓값 기준".into()
        } else {
            "메모리 · GiB · 예시".into()
        }
    } else if ui.board.single_turn {
        "에이전트 메모리".into()
    } else {
        T::MemHost.text(l).into()
    };
    let r = if a.height >= 3 {
        panel(b, a, span(format!(" {header} "), TEXT), EDGE)
    } else if let Some(host) = &host {
        let label = format!("{}  ", T::MemHostOnly.fill(l, &[("host", host)]));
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
                T::MemShort.text(l)
            } else {
                T::MemUnread.text(l)
            }
        } else if demo {
            if a.width >= 53 {
                "메모리 예시 · GiB"
            } else {
                "램 예시 GiB"
            }
        } else if ui.board.single_turn {
            "메모리"
        } else {
            T::MemHostShort.text(l)
        };
        let label = format!("{label} ");
        let x = Line::from(label.as_str()).width() as u16;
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
                T::MemEmpty.text(l)
            },
            MUTED,
        );
        return;
    };
    if !demo {
        let summary = if r.width >= 55 {
            let more = T::MemDetails.text(l);
            format!("{}   ·   {}   ·   {more}", first.name, first.note)
        } else if data.len() > 1 || !first.local {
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
    if hosts.len() == 1 && host.local {
        return Some(T::MemThisHost.fill(ui.locale, &[("note", &host.note)]));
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
