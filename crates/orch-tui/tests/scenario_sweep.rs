//! Every official Mock scenario (DESIGN.md §27.13), at its start and at each snapshot its
//! script produces, goes through the screen's read-only projection. Each page the keys
//! reach then draws inside its slot at every terminal size, including ones too small for
//! any panel.
use orch_contract::Snapshot;
use orch_mock::{MockEngine, scenario_names};
use orch_tui::maedeup::{Maedeup, Page};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Cell,
    crossterm::event::{
        KeyCode::{self, Char, Enter, Esc},
        KeyEvent, KeyModifiers,
    },
    layout::Rect,
};

const SIZES: [(u16, u16); 5] = [(160, 48), (100, 30), (80, 24), (48, 14), (40, 12)];

/// Home, settings, the new-goal key, the first review, bottlenecks and the guide. Never `q`.
const KEYS: [KeyCode; 10] = [
    Enter,
    Char('o'),
    Esc,
    Char('/'),
    Esc,
    Enter,
    Esc,
    Char('t'),
    Char('?'),
    Esc,
];

fn draw(ui: &Maedeup, w: u16, h: u16, at: &str) {
    let mut terminal = Terminal::new(TestBackend::new(w + 4, h + 2)).unwrap();
    let slot = Rect::new(2, 1, w, h);
    terminal.draw(|f| f.render_widget(ui, slot)).unwrap();
    let buffer = terminal.backend().buffer();
    for pos in buffer.area.positions().filter(|&p| !slot.contains(p)) {
        assert_eq!(
            buffer[pos],
            Cell::EMPTY,
            "{at}: drawn outside the slot at {pos:?}"
        );
    }
}

fn visit(name: &str, snapshot: &Snapshot, seen: &mut Vec<Page>) {
    for (w, h) in SIZES {
        let at = format!("{name} seq {} at {w}x{h}", snapshot.seq);
        let mut ui = Maedeup::scenario(Some(snapshot));
        draw(&ui, w, h, &at);
        for key in KEYS {
            // A read-only snapshot screen never asks to quit on these keys.
            assert!(!ui.key(KeyEvent::new(key, KeyModifiers::NONE)), "{at}");
            draw(&ui, w, h, &format!("{at} on {:?}", ui.page()));
            if !seen.contains(&ui.page()) {
                seen.push(ui.page());
            }
        }
    }
}

#[test]
fn every_scenario_snapshot_draws_every_page_inside_its_slot() {
    let names = scenario_names().unwrap();
    assert!(names.len() > 50, "{} scenarios", names.len());
    let mut seen = Vec::new();
    for name in &names {
        let mut engine = MockEngine::load(name).unwrap_or_else(|e| panic!("{name}: {e}"));
        let start = engine.scenario_start();
        visit(name, &start, &mut seen);
        let mut last = start.seq;
        let mut steps = 0;
        while !engine.finished() {
            steps += 1;
            assert!(steps < 100_000, "{name}: the script does not end");
            let wait = engine.remaining_s().clamp(0.001, 1.0);
            engine.advance(wait).unwrap();
            if engine.state().seq != last {
                last = engine.state().seq;
                visit(name, engine.state(), &mut seen);
            }
        }
    }
    use Page::*;
    for page in [Home, Review, Bottlenecks, Guide, Settings] {
        assert!(seen.contains(&page), "no scenario reached {page:?}");
    }
    // A new goal is drafted only on local demo data, never over an engine snapshot.
    assert!(!seen.contains(&NewGoal));
}
