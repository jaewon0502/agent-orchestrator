//! Exercise the public widget with a real terminal buffer and a deterministic clock.
use orch_mock::MockEngine;
use orch_tui::{
    link::EngineLink,
    maedeup::{Maedeup, Page, nuri::Mood},
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::{Buffer, Cell},
    crossterm::event::{
        KeyCode::{self, Char, Enter, Esc},
        KeyEvent, KeyModifiers,
    },
    layout::Rect,
};

fn press(ui: &mut Maedeup, code: KeyCode) {
    assert!(!ui.key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn draw(ui: &Maedeup, w: u16, h: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(w + 6, h + 4)).unwrap();
    let slot = Rect::new(3, 2, w, h);
    terminal.draw(|f| f.render_widget(ui, slot)).unwrap();
    let buffer = terminal.backend().buffer();
    for pos in buffer.area.positions().filter(|&p| !slot.contains(p)) {
        assert_eq!(
            buffer[pos],
            Cell::EMPTY,
            "overflow at {pos:?} on {:?}",
            ui.page()
        );
    }
    buffer.clone()
}

#[test]
fn every_panel_respects_an_offset_viewport_even_when_too_small() {
    use Page::*;
    for (w, h) in [
        (100, 30),
        (80, 24),
        (60, 18),
        (48, 14),
        (40, 12),
        (1, 1),
        (0, 0),
        (160, 48),
    ] {
        let mut ui = Maedeup::demo();
        assert_eq!(ui.page(), Welcome);
        draw(&ui, w, h);
        for (key, expected) in [
            (Enter, Home),
            (Enter, Review),
            (Esc, Home),
            (Char('t'), Bottlenecks),
            (Char('?'), Guide),
            (Esc, Bottlenecks),
            (Char('q'), Exit),
        ] {
            press(&mut ui, key);
            assert_eq!(ui.page(), expected);
            draw(&ui, w, h);
        }
    }
}

#[test]
fn read_only_snapshot_cannot_simulate_actions_and_resync_discards_old_rows() {
    let mut link = EngineLink::new(MockEngine::load("home_running").unwrap());
    link.connect().unwrap();
    let mut ui = Maedeup::from_snapshot(link.snapshot());
    press(&mut ui, Enter);
    let original = draw(&ui, 100, 30);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, Char('!'));
    press(&mut ui, Char('r'));
    assert_eq!(ui.page(), Page::Home);
    assert_eq!(draw(&ui, 100, 30), original);
    press(&mut ui, Enter);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    assert_eq!(ui.mood(), Mood::Turn);
    ui.refresh(None);
    let mut disconnected = Maedeup::from_snapshot(None);
    press(&mut disconnected, Enter);
    assert_eq!(ui.page(), Page::Home);
    assert_eq!(ui.mood(), Mood::Rest);
    let offline = draw(&ui, 100, 30);
    assert_ne!(offline, original);
    assert_eq!(offline, draw(&disconnected, 100, 30));
    assert!(link.client_mut().requests().is_empty());
    ui.refresh(link.snapshot());
    assert_eq!(draw(&ui, 100, 30), original);
}

#[test]
fn preview_changes_only_on_explicit_keys_and_injected_time() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Turn);
    let full = draw(&ui, 100, 30);
    for key in ['d', 'm', 'n'] {
        press(&mut ui, Char(key));
        assert_ne!(draw(&ui, 100, 30), full);
        press(&mut ui, Char(key));
        assert_eq!(draw(&ui, 100, 30), full);
    }
    assert!(ui.moving());
    press(&mut ui, Char(' '));
    assert!(!ui.moving());
    let still = draw(&ui, 100, 30);
    ui.set_tick(500);
    assert_eq!(draw(&ui, 100, 30), still);
    press(&mut ui, Char(' '));
    press(&mut ui, Char('!'));
    assert_eq!(ui.mood(), Mood::Rest);
    assert!(!ui.moving());
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, Enter);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Home);
    assert_eq!(ui.mood(), Mood::Merged);
    ui.set_tick(527);
    assert_eq!(ui.mood(), Mood::Merged);
    ui.set_tick(528);
    assert_eq!(ui.mood(), Mood::Turn);
    for _ in 0..2 {
        press(&mut ui, Enter);
        assert_eq!(ui.page(), Page::Review);
        press(&mut ui, Enter);
    }
    assert_eq!(ui.mood(), Mood::Working);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Home);
    draw(&ui, 80, 24);
    press(&mut ui, Char('q'));
    assert!(ui.key(KeyEvent::new(Enter, KeyModifiers::NONE)));
}

#[test]
fn cancelling_exit_from_help_preserves_the_panel_and_its_position() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    press(&mut ui, KeyCode::PageDown);
    let scrolled = draw(&ui, 80, 24);
    press(&mut ui, Char('t'));
    press(&mut ui, KeyCode::Down);
    press(&mut ui, KeyCode::Down);
    let resources = draw(&ui, 80, 24);
    press(&mut ui, Char('?'));
    press(&mut ui, Char('q'));
    press(&mut ui, Esc);
    assert_eq!(ui.page(), Page::Guide);
    press(&mut ui, Esc);
    assert_eq!(ui.page(), Page::Bottlenecks);
    assert_eq!(resources, draw(&ui, 80, 24));
    press(&mut ui, Esc);
    assert_eq!(scrolled, draw(&ui, 80, 24));
}

#[test]
fn only_the_database_decision_triggers_the_sample_merge() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    press(&mut ui, KeyCode::Down);
    press(&mut ui, Enter);
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, KeyCode::Up);
    press(&mut ui, Enter);
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Merged);
    ui.set_tick(28);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, Char('r'));
    assert_eq!(ui.page(), Page::Welcome);
    let mut fresh = Maedeup::demo();
    fresh.set_tick(28);
    assert_eq!(draw(&ui, 100, 30), draw(&fresh, 100, 30));
}

#[test]
fn a_refresh_during_exit_confirmation_cannot_reopen_a_stale_review() {
    let mut ui = Maedeup::demo();
    for code in [Enter, Enter, Char('?'), Char('q')] {
        press(&mut ui, code);
    }
    ui.refresh(None);
    press(&mut ui, Esc);
    press(&mut ui, Esc);
    assert_eq!(ui.page(), Page::Home);
    draw(&ui, 80, 24);
}
