//! The sole owner of terminal modes. Rendering and engine leases live elsewhere.
use super::paste::plain;
use crossterm::{
    clipboard::CopyToClipboard,
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture,
    },
    execute,
    style::Print,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use orch_contract::MessageKey;
use std::{
    env,
    io::{self, IsTerminal, Write, stdout},
    panic::{self, AssertUnwindSafe, catch_unwind, resume_unwind},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Raw(bool),
    Screen(bool),
    Paste(bool),
    FocusReporting(bool),
    Capture(bool),
    ShowCursor,
    /// Let the terminal remember the title of its tab.
    KeepTitle,
    /// How many decisions wait, as the title.
    Badge(usize),
    /// The title from before. A terminal that remembers none makes one of its own again.
    OldTitle,
}

const RESTORE: [Mode; 6] = [
    Mode::Capture(false),
    Mode::FocusReporting(false),
    Mode::Paste(false),
    Mode::Screen(false),
    Mode::ShowCursor,
    Mode::Raw(false),
];

fn apply(mode: Mode) -> io::Result<()> {
    match mode {
        Mode::Raw(true) => terminal::enable_raw_mode(),
        Mode::Raw(false) => terminal::disable_raw_mode(),
        Mode::Screen(true) => execute!(stdout(), EnterAlternateScreen),
        Mode::Screen(false) => execute!(stdout(), LeaveAlternateScreen),
        Mode::Paste(true) => execute!(stdout(), EnableBracketedPaste),
        Mode::Paste(false) => execute!(stdout(), DisableBracketedPaste),
        Mode::FocusReporting(true) => execute!(stdout(), EnableFocusChange),
        Mode::FocusReporting(false) => execute!(stdout(), DisableFocusChange),
        Mode::Capture(true) => execute!(stdout(), EnableMouseCapture),
        Mode::Capture(false) => execute!(stdout(), DisableMouseCapture),
        Mode::ShowCursor => execute!(stdout(), Show),
        Mode::KeepTitle => execute!(stdout(), Print("\x1b[22;0t")),
        Mode::Badge(n) => execute!(stdout(), Print(format!("\x1b]0;({n}) orch\x07"))),
        Mode::OldTitle => execute!(stdout(), Print("\x1b]0;\x07\x1b[23;0t")),
    }
}

/// Own this guard for the lifetime of the event loop. Do not nest it in ratatui::run.
#[must_use]
pub struct Terminal {
    mouse: bool,
    active: Arc<AtomicBool>,
    /// The number in the title, or 0 while the title is the terminal's own.
    badge: Arc<AtomicUsize>,
    apply: Box<dyn FnMut(Mode) -> io::Result<()> + Send>,
}

impl Terminal {
    pub fn enter(mouse: bool) -> io::Result<Self> {
        if !io::stdin().is_terminal() || !stdout().is_terminal() || terminal::is_raw_mode_enabled()?
        {
            return Err(io::Error::other("expected an idle interactive terminal"));
        }
        let guard = Self::start(mouse, apply)?;
        let (active, badge) = (Arc::clone(&guard.active), Arc::clone(&guard.badge));
        restore_before_panics(move || take_down(&active, &badge, apply));
        let (active, badge) = (Arc::clone(&guard.active), Arc::clone(&guard.badge));
        restore_before_signals(Some(Box::new(move || take_down(&active, &badge, apply))));
        Ok(guard)
    }

    fn start(
        mouse: bool,
        apply: impl FnMut(Mode) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let mut guard = Self {
            mouse,
            active: Arc::default(),
            badge: Arc::default(),
            apply: Box::new(apply),
        };
        guard.resume()?;
        Ok(guard)
    }

    fn resume(&mut self) -> io::Result<()> {
        (self.apply)(Mode::Raw(true))?;
        self.active.store(true, Ordering::Relaxed);
        for mode in [
            Mode::Screen(true),
            Mode::Paste(true),
            Mode::FocusReporting(true),
            Mode::Capture(self.mouse),
        ] {
            if let Err(error) = (self.apply)(mode) {
                let _ = self.restore();
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn mouse(&self) -> bool {
        self.mouse
    }

    /// Commit the logical switch only after the terminal accepted the write.
    pub fn set_mouse(&mut self, enabled: bool) -> io::Result<()> {
        if !self.active.load(Ordering::Relaxed) {
            return Err(io::Error::other("terminal inactive"));
        }
        if self.mouse != enabled {
            if let Err(error) = (self.apply)(Mode::Capture(enabled)) {
                let _ = (self.apply)(Mode::Capture(self.mouse));
                return Err(error);
            }
            self.mouse = enabled;
        }
        Ok(())
    }

    /// Name the number of waiting decisions in the title of the tab. With none the title is the
    /// one from before. Only for a terminal that [`takes_title`].
    pub fn set_badge(&mut self, waiting: usize) -> io::Result<()> {
        let shown = self.badge.load(Ordering::Relaxed);
        if shown == waiting || !self.active.load(Ordering::Relaxed) {
            return Ok(());
        }
        if shown == 0 {
            (self.apply)(Mode::KeepTitle)?;
        }
        // Before the write: a signal in between gives the title back all the same.
        self.badge.store(waiting, Ordering::Relaxed);
        (self.apply)(if waiting == 0 {
            Mode::OldTitle
        } else {
            Mode::Badge(waiting)
        })
    }

    /// Hand off the normal terminal without stopping the independent lease task.
    pub fn safe_suspend<T>(&mut self, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        if !self.active.load(Ordering::Relaxed) {
            return Err(io::Error::other("terminal inactive"));
        }
        self.restore()?;
        let result = catch_unwind(AssertUnwindSafe(operation));
        let resumed = self.resume();
        match result {
            Ok(value) => resumed.and(value),
            Err(panic) => resume_unwind(panic),
        }
    }

    /// Attempt every step even after an I/O error. Drop retries failed cleanup.
    pub fn restore(&mut self) -> io::Result<()> {
        if !self.active.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut result = Ok(());
        if self.badge.swap(0, Ordering::Relaxed) > 0 {
            result = (self.apply)(Mode::OldTitle);
        }
        for mode in RESTORE {
            result = result.and((self.apply)(mode));
        }
        self.active.store(result.is_err(), Ordering::Relaxed);
        result
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// A panic is reported before the guard is dropped. Leaving the alternate screen only then would
/// take the report with it, so `restore` runs first for a panic of this thread. It must not panic
/// itself, or the program aborts without a report.
pub(crate) fn restore_before_panics(restore: impl Fn() + Send + Sync + 'static) {
    let (owner, report) = (thread::current().id(), panic::take_hook());
    panic::set_hook(Box::new(move |info| {
        if thread::current().id() == owner {
            restore();
        }
        report(info);
    }));
}

/// Leave the modes of a screen that is up, whatever fails on the way.
fn take_down(active: &AtomicBool, badge: &AtomicUsize, apply: impl Fn(Mode) -> io::Result<()>) {
    if active.swap(false, Ordering::Relaxed) {
        if badge.swap(0, Ordering::Relaxed) > 0 {
            let _ = apply(Mode::OldTitle);
        }
        for mode in RESTORE {
            let _ = apply(mode);
        }
    }
}

type Restore = Box<dyn FnOnce() + Send>;

/// A signal that ends the program drops nothing, so its screen would stay behind in the shell.
/// `restore` runs first, and the program then ends of the signal as before. It takes the place of
/// the one before it.
pub(crate) fn restore_before_signals(restore: Option<Restore>) {
    #[cfg(unix)]
    {
        use signal_hook::{
            consts::{SIGHUP, SIGINT, SIGTERM},
            iterator::Signals,
            low_level::emulate_default_handler,
        };
        use std::sync::{Mutex, Once, PoisonError};
        static SCREEN: Mutex<Option<Restore>> = Mutex::new(None);
        static WATCH: Once = Once::new();
        let screen = || SCREEN.lock().unwrap_or_else(PoisonError::into_inner);
        *screen() = restore;
        // For the rest of the program: a signal that is no longer watched would be ignored.
        WATCH.call_once(|| {
            let Ok(mut signals) = Signals::new([SIGHUP, SIGINT, SIGTERM]) else {
                return;
            };
            thread::spawn(move || {
                for signal in signals.forever() {
                    let restore = screen().take();
                    if let Some(restore) = restore {
                        restore();
                    }
                    let _ = emulate_default_handler(signal);
                }
            });
        });
    }
    #[cfg(not(unix))]
    drop(restore);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyRoute {
    /// The terminal accepted the escape sequence. OSC 52 has no write acknowledgement.
    Osc52,
    Pbcopy,
    Wayland,
    Xclip,
    /// Keep the selection available for the terminal's native drag gesture.
    Manual,
}

/// Whether this terminal is known to take OSC 52 (§26.9). iTerm2 asks for a setting first and
/// Terminal.app has none, so neither is in the list. SSH hands on TERM but not TERM_PROGRAM.
pub fn takes_osc52(var: impl Fn(&str) -> Option<String>) -> bool {
    let is = |name, known: &[&str]| var(name).is_some_and(|v| known.contains(&v.as_str()));
    is(
        "TERM_PROGRAM",
        &["WezTerm", "ghostty", "kitty", "Alacritty", "vscode"],
    ) || is(
        "TERM",
        &[
            "wezterm",
            "xterm-ghostty",
            "xterm-kitty",
            "alacritty",
            "foot",
        ],
    )
}

/// Whether this terminal is known to show a title and to keep the escape sequence off the
/// screen. A text console shows none, and an unknown terminal may print it.
pub fn takes_title(var: impl Fn(&str) -> Option<String>) -> bool {
    const KNOWN: [&str; 11] = [
        "xterm",
        "screen",
        "tmux",
        "rxvt",
        "alacritty",
        "foot",
        "wezterm",
        "ghostty",
        "konsole",
        "vte",
        "kitty",
    ];
    var("TERM").is_some_and(|term| KNOWN.iter().any(|known| term.starts_with(known)))
}

/// How to drag past the mouse mode in this terminal (§26.13).
pub fn select_bypass() -> MessageKey {
    match env::var("TERM_PROGRAM").as_deref() {
        Ok("Apple_Terminal") => MessageKey::OnboardSelectBypassTerminalApp,
        Ok("iTerm.app") => MessageKey::OnboardSelectBypassIterm2,
        Ok("WezTerm" | "ghostty" | "kitty" | "Alacritty" | "vscode" | "tmux") => {
            MessageKey::OnboardSelectBypassShiftDrag
        }
        _ => MessageKey::OnboardSelectBypassUnknown,
    }
}

/// Only for an explicit selected-text copy or a validated command/URL copy (§26.9).
/// The caller gets OSC 52 capability from TerminalInfo. Never run the selected text.
pub fn copy(text: &str, osc52_supported: bool) -> CopyRoute {
    let ssh = env::var_os("SSH_TTY").is_some() || env::var_os("SSH_CONNECTION").is_some();
    copy_with(
        text,
        osc52_supported && stdout().is_terminal(),
        ssh,
        |route, text| match route {
            CopyRoute::Osc52 => {
                execute!(stdout(), CopyToClipboard::to_clipboard_from(text)).is_ok()
            }
            CopyRoute::Pbcopy => cfg!(target_os = "macos") && native("/usr/bin/pbcopy", &[], text),
            CopyRoute::Wayland => {
                env::var_os("WAYLAND_DISPLAY").is_some() && native("wl-copy", &[], text)
            }
            CopyRoute::Xclip => {
                env::var_os("DISPLAY").is_some()
                    && native("xclip", &["-selection", "clipboard"], text)
            }
            CopyRoute::Manual => false,
        },
    )
}

fn copy_with(
    text: &str,
    osc52: bool,
    ssh: bool,
    mut send: impl FnMut(CopyRoute, &str) -> bool,
) -> CopyRoute {
    use CopyRoute::*;
    let text = plain(text);
    if !text.is_empty() {
        // Keep the base64 payload below 96 KiB. Many terminal relays silently
        // discard large OSC strings, so prefer a verifiable fallback above it.
        if osc52 && text.len() <= 72 * 1024 && send(Osc52, &text) {
            return Osc52;
        }
        if !ssh {
            for route in [Pbcopy, Wayland, Xclip] {
                if send(route, &text) {
                    return route;
                }
            }
        }
    }
    Manual
}

// A helper may hang before reading a large selection. Bound both pipe writes and exit.
fn native(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let mut input = child.stdin.take().expect("piped stdin");
    let bytes = text.as_bytes().to_vec();
    let writer = thread::Builder::new().spawn(move || input.write_all(&bytes));
    let deadline = Instant::now() + Duration::from_millis(750);
    if let Ok(writer) = writer {
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) if writer.is_finished() => {
                    return status.success() && matches!(writer.join(), Ok(Ok(())));
                }
                Ok(_) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use Mode::*;
    use std::sync::Mutex;

    fn setup(mouse: bool) -> [Mode; 5] {
        [
            Raw(true),
            Screen(true),
            Paste(true),
            FocusReporting(true),
            Capture(mouse),
        ]
    }

    fn fake(trace: &Arc<Mutex<Vec<Mode>>>, fail: usize) -> io::Result<Terminal> {
        let trace = trace.clone();
        Terminal::start(true, move |mode| {
            let mut events = trace.lock().unwrap();
            events.push(mode);
            if events.len() == fail {
                Err(io::Error::other("injected failure"))
            } else {
                Ok(())
            }
        })
    }

    #[test]
    fn capture_toggle_and_editor_cancel_keep_the_return_pane_and_scroll() {
        use super::super::{Context, Focus, Intent, Interaction, mouse::Rect};
        use crate::link::InputFrame;
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut ui = Interaction::default();
        let area = Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 2,
        };
        ui.mouse
            .set_region(Focus::LivePeek, area, "가\n나\n다\n라", true);
        ui.mouse.scroll_key(Focus::LivePeek, KeyCode::Up);
        assert_eq!(ui.mouse.offset(Focus::LivePeek), 1);
        let trace = Arc::default();
        let mut terminal = fake(&trace, 0).unwrap();
        let frame = InputFrame::default();
        let now = Instant::now();
        let send = |ui: &mut Interaction, terminal: &mut Terminal, event| {
            ui.handle_terminal(event, now, Context::from_frame(&frame, None), terminal)
                .unwrap()
        };
        for event in [
            Event::Key(KeyCode::Tab.into()),
            Event::Key(KeyCode::Char('ㅑ').into()),
            Event::Paste("한글\n!qㅔ".into()),
        ] {
            assert_eq!(send(&mut ui, &mut terminal, event), Intent::None);
        }
        let toggle = Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        for capture in [false, true] {
            assert_eq!(
                send(&mut ui, &mut terminal, toggle.clone()),
                Intent::MouseChanged(capture)
            );
            let edit = ui.edit_paste(&mut terminal, |text| {
                assert!(trace.lock().unwrap().ends_with(&RESTORE));
                assert_eq!(text, "한글\n!qㅔ");
                Ok(None)
            });
            assert_eq!(edit.unwrap(), Intent::EditorCancelled);
            assert!(trace.lock().unwrap().ends_with(&setup(capture)));
            assert_eq!(terminal.mouse(), capture);
            assert_eq!(ui.focus(), Focus::Input);
            assert_eq!(ui.draft().text(), "한글\n!qㅔ");
            assert_eq!(ui.draft().chips().len(), 1);
            assert_eq!(ui.mouse.offset(Focus::LivePeek), 1);
        }
        assert_eq!(
            send(&mut ui, &mut terminal, Event::Key(KeyCode::Esc.into())),
            Intent::None
        );
        assert_eq!(ui.focus(), Focus::Cards);
    }

    #[test]
    fn editing_a_paste_restores_capture_and_keeps_a_newer_draft_after_an_ack() {
        use super::super::{Intent, Interaction};
        let mut ui = Interaction::default();
        assert!(ui.draft.paste("편집 전\n코드", false));
        ui.submitted = Some(true);
        let trace = Arc::default();
        let mut terminal = fake(&trace, 0).unwrap();
        terminal.set_mouse(false).unwrap();
        let result = ui.edit_paste(&mut terminal, |source| {
            assert!(trace.lock().unwrap().ends_with(&RESTORE));
            assert_eq!(source, "편집 전\n코드");
            Ok(Some("편집 후\n!qㅔ".into()))
        });
        assert_eq!(result.unwrap(), Intent::PasteEdited);
        assert!(trace.lock().unwrap().ends_with(&setup(false)));
        ui.finish_submission(true);
        assert_eq!(ui.draft.text(), "편집 후\n!qㅔ");
        assert!(!terminal.mouse());
    }

    #[test]
    fn saved_paste_remains_in_memory_if_reentering_raw_mode_fails() {
        use super::super::Interaction;
        let mut ui = Interaction::default();
        assert!(ui.draft.paste("가\n나", false));
        let mut terminal = fake(&Arc::default(), setup(true).len() + RESTORE.len() + 1).unwrap();
        assert!(
            ui.edit_paste(&mut terminal, |_| Ok(Some("저장\n됨".into())))
                .is_err()
        );
        assert_eq!(ui.draft.text(), "저장\n됨");
    }

    #[test]
    fn unsuccessful_and_equivalent_saves_preserve_the_pending_submission() {
        use super::super::{Intent, Interaction};
        let mut ui = Interaction::default();
        assert!(ui.draft.paste("한\n글", false));
        ui.submitted = Some(true);
        let mut terminal = fake(&Arc::default(), 0).unwrap();
        for (save, expected) in [
            (Ok(None), Intent::EditorCancelled),
            (Err(io::ErrorKind::NotFound), Intent::EditorFailed),
            (Err(io::ErrorKind::FileTooLarge), Intent::TooLarge),
            (Ok(Some("한\r\n글".to_owned())), Intent::None),
        ] {
            let result = ui.edit_paste(&mut terminal, |_| save.map_err(io::Error::from));
            assert_eq!(result.unwrap(), expected);
            assert_eq!(ui.draft.text(), "한\n글");
            assert_eq!(ui.draft.chips().len(), 1);
        }
        ui.finish_submission(true);
        assert!(ui.draft.text().is_empty());
    }

    #[test]
    fn partial_setup_and_unwind_restore_every_mode() {
        for fail in 2..=setup(true).len() {
            let trace = Arc::default();
            assert!(fake(&trace, fail).is_err());
            assert!(trace.lock().unwrap().ends_with(&RESTORE));
        }
        let trace = Arc::default();
        let result = catch_unwind(|| {
            let _terminal = fake(&trace, setup(true).len() + 2).unwrap(); // disabling focus reporting
            panic!("simulated event loop panic");
        });
        assert!(result.is_err());
        assert!(trace.lock().unwrap().ends_with(&RESTORE));
    }

    #[test]
    fn a_panic_is_reported_on_the_normal_screen() {
        let trace: Arc<Mutex<Vec<Mode>>> = Arc::default();
        let reported = Arc::new(Mutex::new(Vec::new()));
        let original = panic::take_hook();
        let (seen, out, owner) = (trace.clone(), reported.clone(), thread::current().id());
        panic::set_hook(Box::new(move |_| {
            // Other tests panic at the same time.
            if thread::current().id() == owner {
                out.lock().unwrap().push(seen.lock().unwrap().clone());
            }
        }));
        let terminal = fake(&trace, 0).unwrap();
        let (events, active) = (trace.clone(), Arc::clone(&terminal.active));
        restore_before_panics(move || {
            take_down(&active, &AtomicUsize::new(0), |mode| {
                events.lock().unwrap().push(mode);
                Ok(())
            });
        });
        // The screen goes on after a panic of a helper.
        let helper = thread::spawn(|| panic!("simulated helper panic"));
        assert!(helper.join().is_err());
        assert_eq!(*trace.lock().unwrap(), setup(true));
        let result = catch_unwind(AssertUnwindSafe(move || {
            let _terminal = terminal;
            panic!("simulated event loop panic");
        }));
        panic::set_hook(original);
        assert!(result.is_err());
        let restored = [&setup(true)[..], &RESTORE].concat();
        assert_eq!(*trace.lock().unwrap(), restored);
        assert_eq!(*reported.lock().unwrap(), [restored]);
    }

    /// The screen of the test below, in a process that a signal can end.
    #[cfg(unix)]
    #[test]
    fn child_with_a_screen() {
        let Some(up) = env::var_os("ORCH_TEST_SCREEN_UP") else {
            return;
        };
        let print = |mode| writeln!(io::stderr(), "{mode:?}");
        let mut terminal = Terminal::start(true, print).unwrap();
        let (active, badge) = (Arc::clone(&terminal.active), Arc::clone(&terminal.badge));
        restore_before_signals(Some(Box::new(move || take_down(&active, &badge, print))));
        terminal.set_badge(2).unwrap();
        if up == "0" {
            terminal.restore().unwrap();
        }
        writeln!(io::stderr(), "ready").unwrap();
        thread::sleep(Duration::from_secs(60));
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_ends_the_program_after_its_screen() {
        use std::{
            io::{BufRead, BufReader},
            os::unix::process::ExitStatusExt,
        };
        let restored = [&OldTitle].into_iter().chain(&RESTORE);
        let restored: Vec<String> = restored.map(|m| format!("{m:?}")).collect();
        for (name, number) in [("HUP", 1), ("INT", 2), ("TERM", 15)] {
            for (up, want) in [("1", &restored[..]), ("0", &[])] {
                let mut child = Command::new(env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "interaction::terminal::tests::child_with_a_screen",
                    ])
                    .arg("--nocapture")
                    .env("ORCH_TEST_SCREEN_UP", up)
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
                assert!(lines.any(|l| l.unwrap() == "ready"));
                let kill = [format!("-{name}"), child.id().to_string()];
                assert!(Command::new("kill").args(kill).status().unwrap().success());
                let after: Vec<String> = lines.map(Result::unwrap).collect();
                assert_eq!(after, want, "{name} {up}");
                assert_eq!(child.wait().unwrap().signal(), Some(number), "{name} {up}");
            }
        }
    }

    #[test]
    fn failed_mouse_write_rolls_back_and_a_failed_editor_restores_the_current_setting() {
        let trace = Arc::default();
        let mut terminal = fake(&trace, setup(true).len() + 1).unwrap();
        assert_eq!(*trace.lock().unwrap(), setup(true));
        assert!(terminal.set_mouse(false).is_err());
        assert!(terminal.mouse());
        terminal.set_mouse(false).unwrap();
        terminal.set_mouse(false).unwrap();
        assert_eq!(
            &trace.lock().unwrap()[setup(true).len()..],
            &[Capture(false), Capture(true), Capture(false)]
        );
        let result: io::Result<()> = terminal.safe_suspend(|| {
            assert!(trace.lock().unwrap().ends_with(&RESTORE));
            Err(io::Error::other("external editor failed"))
        });
        assert!(result.is_err());
        assert!(!terminal.mouse());
        assert!(trace.lock().unwrap().ends_with(&setup(false)));
        terminal.restore().unwrap();
        assert!(terminal.set_mouse(true).is_err());
        let count = trace.lock().unwrap().len();
        drop(terminal);
        assert_eq!(trace.lock().unwrap().len(), count);
    }

    #[test]
    fn the_title_names_what_waits_and_is_given_back() {
        let trace = Arc::default();
        let mut terminal = fake(&trace, 0).unwrap();
        for waiting in [0, 1, 1, 3, 0, 0, 2] {
            terminal.set_badge(waiting).unwrap();
        }
        let titles = [KeepTitle, Badge(1), Badge(3), OldTitle, KeepTitle, Badge(2)];
        assert_eq!(trace.lock().unwrap()[setup(true).len()..], titles);
        // Another program gets its own title, and the number comes back after it.
        trace.lock().unwrap().clear();
        terminal
            .safe_suspend(|| {
                let seen = trace.lock().unwrap().clone();
                assert_eq!(seen[0], OldTitle);
                assert_eq!(seen[1..], RESTORE);
                Ok(())
            })
            .unwrap();
        terminal.set_badge(2).unwrap();
        assert!(trace.lock().unwrap().ends_with(&[KeepTitle, Badge(2)]));
        drop(terminal);
        let given_back = [&[OldTitle][..], &RESTORE].concat();
        assert!(trace.lock().unwrap().ends_with(&given_back));
    }

    #[test]
    fn a_terminal_that_may_print_the_title_gets_none() {
        let term = |value: Option<&'static str>| {
            takes_title(move |name| value.filter(|_| name == "TERM").map(str::to_owned))
        };
        for known in [
            "xterm-256color",
            "tmux-256color",
            "xterm-kitty",
            "alacritty",
        ] {
            assert!(term(Some(known)), "{known}");
        }
        for unknown in [None, Some(""), Some("dumb"), Some("linux"), Some("vt100")] {
            assert!(!term(unknown), "{unknown:?}");
        }
    }

    #[test]
    fn suspend_never_hands_off_a_dirty_terminal_and_resumes_before_unwinding() {
        let trace = Arc::default();
        let mut terminal = fake(&trace, setup(true).len() + 2).unwrap();
        let result: io::Result<()> = terminal.safe_suspend(|| unreachable!());
        assert!(result.is_err());
        assert!(trace.lock().unwrap().ends_with(&RESTORE));
        drop(terminal);
        assert!(trace.lock().unwrap().ends_with(&RESTORE.repeat(2)));

        let mut terminal = fake(&trace, 0).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _ = terminal.safe_suspend::<()>(|| panic!("handoff panic"));
        }));
        assert!(result.is_err());
        assert!(trace.lock().unwrap().ends_with(&setup(true)));
        drop(terminal);
        assert!(trace.lock().unwrap().ends_with(&RESTORE));
    }

    #[test]
    fn copy_uses_only_plain_selected_text_and_stops_at_first_success() {
        use CopyRoute::*;
        let mut tried = Vec::new();
        let route = copy_with("한\x1b]52;c;abc\x07글\n!", true, false, |route, text| {
            assert_eq!(text, "한글\n!");
            tried.push(route);
            route == Wayland
        });
        assert_eq!(route, Wayland);
        assert_eq!(tried, [Osc52, Pbcopy, Wayland]);
        assert_eq!(copy_with("A", false, false, |_, _| false), Manual);
        assert_eq!(
            copy_with("\x1b[m", true, false, |_, _| unreachable!()),
            Manual
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_large_native_copy_reaches_the_helper_as_exact_utf8_or_falls_back() {
        // cmp acts as a clipboard sink. It reads only the fake selection on stdin.
        let mut expected = tempfile::NamedTempFile::new().unwrap();
        let selection = "한글 e\u{301}🙂\n".repeat(12_000);
        expected.write_all(selection.as_bytes()).unwrap();
        let args = [expected.path().to_str().unwrap(), "-"];
        let route = copy_with(&selection, true, false, |route, text| {
            assert_eq!(route, CopyRoute::Pbcopy);
            native("cmp", &args, text)
        });
        assert_eq!(route, CopyRoute::Pbcopy);
        assert_eq!(
            copy_with("한글", false, false, |_, text| native("cmp", &args, text)),
            CopyRoute::Manual
        );
    }

    #[test]
    fn ssh_never_reaches_the_remote_clipboard() {
        use CopyRoute::*;
        assert_eq!(copy_with("A", false, true, |_, _| unreachable!()), Manual);
        assert_eq!(
            copy_with(&"가".repeat(25_000), true, true, |_, _| unreachable!()),
            Manual
        );
        for success in [true, false] {
            let route = copy_with("A", true, true, |route, _| {
                assert_eq!(route, Osc52);
                success
            });
            assert_eq!(route, if success { Osc52 } else { Manual });
        }
    }

    #[test]
    fn only_a_terminal_known_to_take_osc_52_gets_it() {
        let with = |name: &'static str, value: &'static str| {
            takes_osc52(move |asked| (asked == name).then(|| value.to_owned()))
        };
        assert!(with("TERM_PROGRAM", "ghostty") && with("TERM_PROGRAM", "WezTerm"));
        // Over SSH only TERM arrives.
        assert!(with("TERM", "xterm-kitty"));
        for (name, value) in [
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("TERM_PROGRAM", "iTerm.app"),
            ("TERM", "xterm-256color"),
            ("TERM", "tmux-256color"),
        ] {
            assert!(!with(name, value), "{value}");
        }
        assert!(!takes_osc52(|_| None));
    }
}
