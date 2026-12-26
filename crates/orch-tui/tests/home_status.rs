//! What the operating home may not claim: a host is fine only if the engine gave a fresh
//! reading and called it normal, and a count outside its total is not a progress report.
use orch_contract::{MessageKey, Snapshot};
use orch_mock::MockEngine;
use orch_tui::maedeup::{Maedeup, metrics::AgentMemory};
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    text::Span,
};

const SIZES: [(u16, u16); 4] = [(100, 50), (100, 34), (60, 20), (48, 15)];

fn screen(ui: &Maedeup, (w, h): (u16, u16)) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| f.render_widget(ui, f.area())).unwrap();
    let buffer = term.backend().buffer();
    let mut out = String::new();
    for y in 0..h {
        let mut x = 0;
        while x < w {
            let glyph = buffer[(x, y)].symbol();
            out.push_str(glyph);
            x += Span::raw(glyph).width().max(1) as u16;
        }
        out.push('\n');
    }
    out
}

fn running() -> Snapshot {
    let mock = MockEngine::load("home_running").unwrap();
    mock.state().clone()
}

fn home(s: &Snapshot) -> Maedeup {
    let mut ui = Maedeup::from_snapshot(Some(s));
    assert!(!ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    ui
}

/// The memory panel with all that it says, whatever the memory is like.
fn unfold(ui: &mut Maedeup) {
    if !screen(ui, SIZES[0]).contains("┌ 메모리") {
        press(ui, 'h');
    }
}

/// The home with two workers of these readings.
fn workers(s: &Snapshot, mib: [Option<u64>; 2]) -> Maedeup {
    let mut ui = home(s);
    let samples = ["C", "X"].into_iter().zip(mib);
    ui.set_local_memory(
        samples
            .map(|(label, mib)| AgentMemory {
                label: label.into(),
                bytes: mib.map(|n| n << 20),
            })
            .collect(),
    );
    ui
}

/// The same with its memory panel open.
fn measured(s: &Snapshot, mib: [Option<u64>; 2]) -> Maedeup {
    let mut ui = workers(s, mib);
    unfold(&mut ui);
    ui
}

/// The snapshot with this reading of its only host.
fn host(level: Option<&str>, free: Option<f64>, stale: bool) -> Snapshot {
    let mut s = running();
    let mut why = s.todo.decide_now[0].title.clone();
    why.args.clear();
    why.text_args.clear();
    why.key = MessageKey::PlaceBlockedStaleSample;
    let place = &mut s.places[0];
    place.pressure = level.map(str::to_owned);
    place.free_gib = free;
    place.blocked_reason = stale.then_some(why);
    s
}

/// The title of the memory panel, or the memory row where there is no room for a panel.
fn memory(page: &str) -> &str {
    let mut rows = page.lines().filter(|row| {
        ["┌ 메모리", " 메모리"]
            .iter()
            .any(|s| row.trim_start_matches(' ').starts_with(s.trim()))
    });
    let row = rows.next().expect(page);
    assert!(rows.next().is_none(), "{page}");
    row
}

#[test]
fn a_host_that_is_not_known_to_be_fine_is_named_beside_the_workers() {
    for (s, says) in [
        (host(None, None, false), "여유 미상"),
        (host(None, Some(9.0), false), "여유 9.0 GiB"),
        (host(Some("normal"), None, false), "여유 미상"),
        (host(Some("normal"), Some(f64::NAN), false), "여유 미상"),
        (host(Some("normal"), Some(9.0), true), "측정 만료"),
        // It reads like the word drawn for `normal`, but the contract has no such level.
        (host(Some("정상"), Some(9.0), false), "여유 9.0 GiB"),
        (host(Some("critical"), Some(0.5), false), "위험"),
    ] {
        for mib in [[Some(32), Some(16)], [None, None]] {
            let ui = measured(&s, mib);
            for size in SIZES {
                let page = screen(&ui, size);
                assert!(memory(&page).contains(says), "{size:?} {says}: {page}");
            }
        }
        // The workers keep their readings, and each is whole or absent.
        let ui = measured(&s, [Some(32), Some(16)]);
        assert!(screen(&ui, SIZES[0]).contains("C 32.0 MiB  X 16.0 MiB"));
        for size in SIZES {
            let page = screen(&ui, size);
            let row = memory(&page);
            assert_eq!(row.contains("32"), row.contains("32.0 MiB"), "{page}");
        }
        let wide = memory(&screen(&ui, SIZES[1])).to_owned();
        assert!(wide.contains("실측 2/2"), "{wide}");
    }
}

#[test]
fn a_second_host_without_a_reading_is_not_hidden_by_a_normal_one() {
    let mut s = running();
    let mut other = s.places[0].clone();
    (other.place, other.kind) = ("build".into(), "ssh_vm".into());
    other.free_gib = None;
    other.pressure = None;
    s.places.push(other);
    for size in SIZES {
        let page = screen(&measured(&s, [Some(32), Some(16)]), size);
        assert!(memory(&page).contains("build 여유 미상"), "{page}");
    }
    // A long name does not push the state out.
    s.places[1].place = "build-machine-with-a-very-long-name-in-the-rack".into();
    for size in SIZES {
        let page = screen(&measured(&s, [Some(32), Some(16)]), size);
        assert!(memory(&page).contains("여유 미상"), "{page}");
    }
}

#[test]
fn two_readings_of_one_host_are_normal_only_if_both_are() {
    let mut s = running();
    let mut again = s.places[0].clone();
    again.pressure = None;
    s.places.push(again);
    let page = screen(&measured(&s, [Some(32), Some(16)]), SIZES[0]);
    assert!(memory(&page).contains("측정값 불일치"), "{page}");
}

#[test]
fn a_normal_host_and_an_empty_list_leave_the_home_as_it_was() {
    let mut nowhere = running();
    nowhere.places.clear();
    for mib in [[Some(32), Some(16)], [None, None]] {
        for size in SIZES {
            let normal = screen(&measured(&running(), mib), size);
            assert!(!normal.contains("호스트"), "{normal}");
            assert_eq!(screen(&measured(&nowhere, mib), size), normal);
        }
    }
    let page = screen(&measured(&nowhere, [Some(32), Some(16)]), SIZES[0]);
    // What is measured has another name on Linux.
    let metric = match std::env::consts::OS {
        "macos" => "실제 점유",
        "linux" => "RSS",
        _ => "메모리",
    };
    let title = format!(" 메모리 · {metric} · 하위 포함 · 실측 2/2 ");
    assert!(memory(&page).contains(&title), "{page}");
}

#[test]
fn a_count_outside_its_total_has_no_bar() {
    for (merged, total, bar) in [
        (0, 12, true),
        (1, 12, true),
        (12, 12, true),
        (13, 12, false),
        (-1, 12, false),
        (1, 0, false),
    ] {
        let mut s = running();
        s.goals[0].cards_merged = merged;
        s.goals[0].cards_total = total;
        let ratio = format!("{merged}/{total}");
        // Wide enough for the bar beside the title and the kind of work.
        for size in [(160, 50), (140, 34)] {
            let page = screen(&home(&s), size);
            let row = page.lines().find(|row| row.contains(&ratio)).expect(&page);
            assert_eq!(row.contains(['━', '─']), bar, "{size:?}: {row}");
        }
    }
}

#[test]
fn a_narrow_home_keeps_the_count_of_readings_and_the_largest_one() {
    let s = host(None, None, false);
    let mut ui = measured(&s, [None, None]);
    let sample = |label: &str, bytes| AgentMemory {
        label: label.into(),
        bytes,
    };
    ui.set_local_memory(vec![
        sample("X·C00015·A3", None),
        sample("C·C00012·A31", Some(1023 << 20)),
    ]);
    let page = screen(&ui, (48, 15));
    assert!(memory(&page).contains("1023.0 MiB +1 t"), "{page}");
    // Enough rows for the panel, and too few columns for its whole title.
    let page = screen(&ui, (48, 50));
    assert!(memory(&page).contains("여유 미상 · 실측 1/2"), "{page}");
}

fn press(ui: &mut Maedeup, c: char) {
    assert!(!ui.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)));
}

#[test]
fn the_memory_row_unfolds_only_while_memory_runs_short_or_the_person_asks() {
    const PANEL: &str = "┌ 메모리";
    let size = SIZES[0];
    let (calm, short) = (running(), host(Some("critical"), Some(0.5), false));
    let two = [Some(32), Some(16)];
    let mut ui = workers(&calm, two);
    assert!(!screen(&ui, size).contains(PANEL));
    // `h`, and the same key on the Korean layout.
    for key in ['h', 'ㅗ'] {
        press(&mut ui, key);
        assert!(screen(&ui, size).contains(PANEL));
        press(&mut ui, key);
        assert!(!screen(&ui, size).contains(PANEL));
    }
    ui.refresh(Some(&short));
    assert!(screen(&ui, size).contains(PANEL));
    // The person may fold it, and the next shortage opens it again.
    press(&mut ui, 'h');
    assert!(!screen(&ui, size).contains(PANEL));
    ui.refresh(Some(&short));
    assert!(!screen(&ui, size).contains(PANEL));
    ui.refresh(Some(&calm));
    assert!(!screen(&ui, size).contains(PANEL));
    ui.refresh(Some(&short));
    assert!(screen(&ui, size).contains(PANEL));
    // What is not known is no shortage: the row says so.
    for s in [
        host(None, None, false),
        host(Some("critical"), Some(0.5), true),
    ] {
        assert!(!screen(&workers(&s, two), size).contains(PANEL));
    }
}

/// The rows of the home that have the background of a selection, and the colour behind them.
fn lit(ui: &Maedeup, (w, h): (u16, u16)) -> Vec<String> {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| f.render_widget(ui, f.area())).unwrap();
    let buffer = term.backend().buffer();
    let plain = [0x0b0f17, 0x111724].map(ratatui::style::Color::from_u32);
    let row = |y| {
        let cells = (0..w).map(|x| &buffer[(x, y)]);
        // A badge has a colour of its own behind its words.
        let lit = cells.clone().filter(|c| !plain.contains(&c.bg)).count();
        let text: String = cells.map(|c| c.symbol()).collect();
        (lit > usize::from(w) / 2).then_some(text)
    };
    (0..h).filter_map(row).collect()
}

#[test]
fn only_the_selected_row_has_a_background_and_a_failing_card_has_a_red_edge() {
    let s = running();
    let ui = home(&s);
    // The three lines of the first decision, and none of the cards that are held.
    let shown = lit(&ui, (120, 40));
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert!(shown[2].contains("C00019"), "{shown:?}");

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| f.render_widget(&ui, f.area())).unwrap();
    let buffer = term.backend().buffer();
    let red = ratatui::style::Color::from_u32(0xff6675);
    let mut edges = 0;
    for y in 0..40 {
        let bars = (1..119).filter(|&x| buffer[(x, y)].symbol() == "┃" && buffer[(x, y)].fg == red);
        for x in bars {
            // The id and the state of the same card are red too.
            assert_eq!(buffer[(x + 2, y)].symbol(), "C");
            assert_eq!(buffer[(x + 2, y)].fg, red);
            edges += 1;
        }
    }
    // Two held cards and one that waits for its environment.
    assert_eq!(edges, 3);
}

#[test]
fn the_goal_row_says_where_its_cards_are() {
    let s = running();
    // C00017 asks for a package while it runs, so it waits for the person like the two holds.
    for size in [(160, 50), (120, 40), (80, 24)] {
        let page = screen(&home(&s), size);
        assert!(page.contains("구현 5 · 내 차례 3"), "{size:?}\n{page}");
    }
    assert!(screen(&home(&s), (160, 50)).contains("⇢ 병합 1"));
    // A finished goal has nothing on its way.
    let mut done = s.clone();
    for card in &mut done.cards {
        card.state = orch_contract::CardState::Merged;
    }
    done.todo.decide_now.clear();
    let page = screen(&home(&done), (120, 40));
    assert!(
        !page.contains("구현") && !page.contains("내 차례"),
        "{page}"
    );
}
