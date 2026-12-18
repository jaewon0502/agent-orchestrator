//! Local terminal diagnostics, with no engine actions, clipboard writes or text logging.
//! Run with --smoke for a non-interactive mode round trip or press Ctrl+D to finish.
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    terminal::{is_raw_mode_enabled, size},
};
use orch_mock::MockEngine;
use orch_tui::{
    interaction::{Context, Focus, Intent, Interaction, mouse::Rect, terminal::Terminal},
    link::EngineLink,
};
use std::{
    io,
    time::{Duration, Instant},
};

fn main() -> io::Result<()> {
    let mut link = EngineLink::new(MockEngine::load("home_quota_levels").unwrap());
    link.connect().unwrap();
    let mut input = Interaction::default();
    let mut terminal = Terminal::enter(true)?;
    let (width, height) = size()?;
    let _ = input.handle(
        Event::Resize(width, height),
        Instant::now(),
        Context::new(&link),
        true,
    );
    let toggle = Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    for enabled in [false, true] {
        assert_eq!(
            input.handle_terminal(
                toggle.clone(),
                Instant::now(),
                Context::new(&link),
                &mut terminal
            )?,
            Intent::MouseChanged(enabled)
        );
        terminal.safe_suspend(|| {
            assert!(!is_raw_mode_enabled()?);
            Ok(())
        })?;
        assert!(is_raw_mode_enabled()?);
        assert_eq!(terminal.mouse(), enabled);
    }
    if std::env::args().nth(1).as_deref() != Some("--smoke") {
        println!(
            "Mock input probe. / to type, Ctrl+E to edit a paste, Ctrl+T for mouse, Ctrl+D to finish.\r"
        );
        input.mouse.set_region(
            Focus::Todo,
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            "한글 abc\n테스트",
            false,
        );
        while event::poll(Duration::from_secs(60))? {
            let event = event::read()?;
            if event == Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)) {
                break;
            }
            let source = match &event {
                Event::Key(_) => "key",
                Event::Paste(_) => "paste",
                Event::Mouse(_) => "mouse",
                Event::Resize(..) => "resize",
                Event::FocusGained => "focus-gained",
                Event::FocusLost => "focus-lost",
            };
            let intent =
                input.handle_terminal(event, Instant::now(), Context::new(&link), &mut terminal)?;
            match intent {
                Intent::CopyResult(route) => eprintln!("copy={route:?}\r"),
                Intent::PasteEdited => eprintln!("editor=saved\r"),
                Intent::EditorCancelled => eprintln!("editor=cancelled\r"),
                Intent::EditorFailed => eprintln!("editor=failed\r"),
                Intent::Redacted => eprintln!("draft=redacted\r"),
                Intent::TooLarge => eprintln!("draft=too-large\r"),
                _ => {}
            }
            if let Intent::Resize(width, height) = intent {
                eprintln!("viewport={width}x{height}\r");
                input.mouse.set_region(
                    Focus::Todo,
                    Rect {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    "한글 abc\n테스트",
                    false,
                );
            }
            // Keep stdout attached to the real terminal even when collecting diagnostics.
            // Never echo a key, selected text or the contents of a paste.
            eprintln!(
                "{source} focus={:?} bytes={} selected={} capture={} submit={} stop={}\r",
                input.focus(),
                input.draft().text().len(),
                input.mouse.selected().map_or(0, str::len),
                terminal.mouse(),
                intent == Intent::Submit,
                intent == Intent::StopAll
            );
        }
    }
    terminal.restore()?;
    assert!(!is_raw_mode_enabled()?);
    assert!(link.client_mut().requests().is_empty());
    eprintln!("input probe complete ({width}x{height})");
    Ok(())
}
