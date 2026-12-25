//! Shared Ratatui session and preferences for the manager view and the preview.
pub use super::live::Observer;
use super::{Maedeup, Preferences, metrics::LocalAgents};
use crate::i18n::ScreenText as T;
use crate::interaction::terminal::{restore_before_panics, restore_before_signals};
use orch_contract::Locale;
use ratatui::{
    DefaultTerminal, Terminal,
    backend::{Backend, CrosstermBackend, TestBackend},
    crossterm::{
        cursor::Show,
        event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
        execute,
        terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
    },
    layout::Size,
    text::Span,
};
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    mem::ManuallyDrop,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Options {
    pub dump: Option<(u16, u16)>,
    pub no_save: bool,
    pub still: bool,
    /// `--mouse` or `--no-mouse`. Without either the setting `ui.mouse` decides (§26.13).
    pub mouse: Option<bool>,
    /// Runs a command of the engine at this terminal and waits for it. `Ctrl+C` should end that
    /// command alone. Without one the screen starts it by itself.
    pub at_keyboard: Option<AtKeyboard>,
}

pub type AtKeyboard = fn(&mut std::process::Command) -> io::Result<std::process::ExitStatus>;

/// An example can advance its own clock and return true when replay is finished.
pub type Replay = Box<dyn FnMut(&mut Maedeup, f64) -> io::Result<bool>>;

/// Open the configured installation in read-only mode. The manual PID and
/// scenario controls are intentionally confined to the example.
#[cfg(unix)]
pub fn watch(root: PathBuf, socket: PathBuf, options: Options, p0: bool) -> io::Result<()> {
    let observer = Observer::installation(root, socket);
    run(
        Maedeup::from_snapshot(None),
        &LocalAgents::default(),
        options,
        None,
        Some(if p0 { observer.p0() } else { observer }),
    )
}

pub fn dimensions(value: &str) -> Option<(u16, u16)> {
    let (cols, rows) = value.split_once('x')?;
    let size = (cols.parse().ok()?, rows.parse().ok()?);
    matches!(size, (1..=500, 1..=200)).then_some(size)
}

fn dump(mut ui: Maedeup, (width, height): (u16, u16)) -> io::Result<()> {
    ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut terminal =
        Terminal::new(TestBackend::new(width, height)).expect("infallible test backend");
    terminal
        .draw(|f| f.render_widget(&ui, f.area()))
        .expect("infallible test backend");
    let buffer = terminal.backend().buffer();
    let mut out = io::stdout().lock();
    for y in 0..height {
        let mut row = String::new();
        let mut x = 0;
        while x < width {
            let symbol = buffer[(x, y)].symbol();
            row.push_str(symbol);
            // Omit the continuation cell of each wide glyph, including Hangul.
            x += Span::raw(symbol).width().max(1) as u16;
        }
        if let Err(error) = writeln!(out, "{}", row.trim_end()) {
            // A downstream pager may have finished reading the frame early.
            if error.kind() == io::ErrorKind::BrokenPipe {
                break;
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Said before any screen, so in the system's language, about the entry `key` where it names one.
fn said(text: T, key: &str) -> String {
    let lang = env::var("LANG").ok();
    text.fill(Locale::of_system(lang.as_deref()), &[("key", key)])
}

/// What is wrong with the display settings, and how to go on without them.
fn unusable(why: T) -> io::Error {
    unusable_entry((why, ""))
}

fn unusable_entry((why, key): (T, &str)) -> io::Error {
    io::Error::other(format!("{} {}", said(why, key), said(T::LookNoSave, "")))
}

/// Keep display preferences separate from engine data and project files.
fn config_home() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| unusable(T::LookNoHome))?
        .canonicalize()?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    if home.starts_with(checkout) {
        return Err(unusable(T::LookInCheckout));
    }
    Ok(home)
}

fn config_path(home: &Path, create: bool) -> io::Result<PathBuf> {
    let mut path = home.to_owned();
    for dir in [".config", "agent-orchestrator"] {
        path.push(dir);
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(unusable(T::LookBadFolder));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if create {
                    let mut dir = fs::DirBuilder::new();
                    #[cfg(unix)]
                    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
                    dir.create(&path)?;
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(path.join("maedeup.json"))
}

fn read_config(path: &Path) -> io::Result<Option<String>> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() && m.len() <= 16 * 1024 => fs::read_to_string(path).map(Some),
        Ok(_) => Err(unusable(T::LookBadFile)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save_config(home: &Path, original: Option<&str>, prefs: Preferences) -> io::Result<()> {
    let path = config_path(home, true)?;
    let temp = path.with_file_name(format!(".maedeup-{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    let result = (|| {
        writeln!(file, "{}", prefs.to_json())?;
        file.sync_all()?;
        drop(file);
        // A second session or editor may have changed this file since launch.
        if read_config(&path)?.as_deref() != original {
            return Err(io::Error::other(said(T::LookChanged, "")));
        }
        fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Beside the display preferences: the person has answered about desktop notifications.
const ASKED: &str = "alerts-asked";

/// The saved display preferences, as they were when a screen opened.
pub(super) struct Saved {
    home: Option<PathBuf>,
    original: Option<String>,
    pub(super) initial: Preferences,
}

impl Saved {
    pub(super) fn load(no_save: bool) -> io::Result<Self> {
        let home = (!no_save).then(config_home).transpose()?;
        let original = if let Some(home) = &home {
            read_config(&config_path(home, false)?)?
        } else {
            None
        };
        let initial = original
            .as_deref()
            .map(Preferences::from_json)
            .transpose()
            .map_err(unusable_entry)?
            .unwrap_or_default();
        Ok(Self {
            home,
            original,
            initial,
        })
    }

    /// Whether the person was never asked about desktop notifications. Without a place to keep
    /// the answer they would be asked every time, so then they are not.
    pub(super) fn may_ask(&self) -> bool {
        let path = self.home.as_deref().map(|home| config_path(home, false));
        path.is_some_and(|path| path.is_ok_and(|path| !path.with_file_name(ASKED).exists()))
    }

    pub(super) fn note_asked(&self) {
        if let Some(Ok(path)) = self.home.as_deref().map(|home| config_path(home, true)) {
            let _ = fs::write(path.with_file_name(ASKED), "");
        }
    }

    pub(super) fn store(&self, prefs: Preferences) -> io::Result<()> {
        match &self.home {
            Some(home) if prefs != self.initial => {
                save_config(home, self.original.as_deref(), prefs)
            }
            _ => Ok(()),
        }
    }
}

/// A cleared full screen to draw on. `Terminal::clear` would first ask the terminal where its
/// cursor is and wait for the answer; the first frame places the cursor anyway.
///
/// It is never dropped: its drop reports a cursor that it cannot show, which panics once the
/// terminal is gone. Whoever leaves the screen shows the cursor.
pub(super) fn blank<B: Backend>(backend: B) -> Result<ManuallyDrop<Terminal<B>>, B::Error> {
    let mut terminal = ManuallyDrop::new(Terminal::new(backend)?);
    terminal.backend_mut().clear()?;
    Ok(terminal)
}

/// Give the terminal back after the read-only view. Unlike `ratatui::restore` it shows the cursor,
/// and it says nothing of a failure: the terminal may be gone, and a report that cannot be written
/// would panic.
fn leave() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
    let _ = execute!(io::stdout(), Show);
}

/// Show the read-only view, and give the terminal back once however that ends: by itself, with an
/// error, a panic or a signal. `ratatui::run` would abort when the terminal is gone (see `leave`).
fn on_screen(show: impl FnOnce(&mut DefaultTerminal) -> io::Result<()>) -> io::Result<()> {
    let up = Arc::new(AtomicBool::new(true));
    let leave = move || {
        if up.swap(false, Ordering::Relaxed) {
            leave();
        }
    };
    restore_before_panics(leave.clone());
    restore_before_signals(Some(Box::new(leave.clone())));
    let ended = (|| {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        // Its drop reports a cursor that it cannot show, and `leave` shows the cursor anyway.
        let mut terminal = ManuallyDrop::new(Terminal::new(CrosstermBackend::new(io::stdout()))?);
        show(&mut terminal)
    })();
    leave();
    restore_before_signals(None);
    ended
}

pub fn run(
    mut ui: Maedeup,
    agents: &LocalAgents,
    options: Options,
    mut replay: Option<Replay>,
    observer: Option<Observer>,
) -> io::Result<()> {
    let Options {
        dump: size,
        no_save,
        still,
        // The read-only view has no mouse, and runs nothing.
        mouse: _,
        at_keyboard: _,
    } = options;
    if let Some(size) = size {
        if let Some(mut client) = observer {
            client.sample().apply(&mut ui);
        }
        if !agents.is_empty() {
            ui.set_local_memory(agents.sample());
        }
        return dump(ui, size);
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(said(T::LookNoTerminal, "")));
    }
    let saved = Saved::load(no_save)?;
    let initial = saved.initial;
    ui.set_preferences(Preferences {
        animate: initial.animate && !still,
        ..initial
    });
    let mut feed = observer.map(Observer::start).transpose()?;
    if feed.is_some() {
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }
    let mut temporary_still = still;
    let start = Instant::now();
    let tick = || (start.elapsed().as_millis() / 100) as u64;
    let mut next = (!agents.is_empty()).then_some(start);
    let mut elapsed = 0;
    on_screen(|terminal| {
        loop {
            if let Some(feed) = feed.as_mut() {
                feed.poll(&mut ui);
            }
            if next.is_some_and(|deadline| deadline <= Instant::now()) {
                ui.set_local_memory(agents.sample());
                next = Some(Instant::now() + Duration::from_secs(2));
            }
            if let Some(advance) = &mut replay {
                let now = start.elapsed().as_secs();
                if now > elapsed {
                    if advance(&mut ui, (now - elapsed) as f64)? {
                        replay = None;
                    }
                    elapsed = now;
                }
            }
            ui.set_tick(tick());
            let drawn = terminal.draw(|f| f.render_widget(&ui, f.area()))?.area;
            // Block indefinitely on idle pages without active measurements.
            let wait = if ui.moving() {
                Some(Duration::from_millis(100))
            } else {
                next.map(|deadline| deadline.saturating_duration_since(Instant::now()))
            };
            let wait = if replay.is_some() {
                let until = (start + Duration::from_secs(elapsed + 1))
                    .saturating_duration_since(Instant::now());
                Some(wait.unwrap_or(until).min(until))
            } else {
                wait
            };
            let wait = if feed.is_some() {
                let quantum = Duration::from_millis(250);
                Some(wait.unwrap_or(quantum).min(quantum))
            } else {
                wait
            };
            if let Some(timeout) = wait
                && !event::poll(timeout)?
            {
                continue;
            }
            if let Event::Key(key) = event::read()? {
                // A key can reach us before the resize notification does. Don't
                // accept it against a stale decision layout, even in demo mode.
                if terminal.size()? != Size::from(drawn) {
                    continue;
                }
                ui.set_tick(tick());
                let animated = ui.preferences().animate;
                if ui.key(key) {
                    return Ok(());
                }
                temporary_still &= animated == ui.preferences().animate;
            }
        }
    })?;
    let mut prefs = ui.preferences();
    if temporary_still {
        prefs.animate = initial.animate;
    }
    saved.store(prefs)
}

#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use std::{
        fs::File,
        io::Read,
        os::unix::{
            ffi::OsStrExt,
            fs::{OpenOptionsExt, PermissionsExt, symlink},
            process::ExitStatusExt,
        },
        process::{Child, Command, ExitStatus, Stdio},
    };

    const CHILD: &str = "ORCH_TEST_READ_ONLY_VIEW";
    /// How the process below ends when the view returns to it.
    pub(in crate::maedeup) const DONE: i32 = 20;
    pub(in crate::maedeup) const FAILED: i32 = 21;
    /// A test may close the terminal now.
    pub(in crate::maedeup) const READY: &[u8] = b"ready to close";

    /// Return once the terminal of this process is gone, so that nothing depends on the timing.
    pub(in crate::maedeup) fn gone() {
        let mut out = io::stdout();
        out.write_all(READY).and_then(|()| out.flush()).unwrap();
        while out.write_all(b" ").and_then(|()| out.flush()).is_ok() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The read-only view of the tests below, in a process that a signal can end.
    #[test]
    fn child_with_the_read_only_view() {
        let Ok(what) = env::var(CHILD) else {
            return;
        };
        let view = |replay: Option<Replay>| {
            let options = Options {
                no_save: true,
                still: true,
                ..Options::default()
            };
            let ui = Maedeup::from_snapshot(None);
            run(ui, &LocalAgents::default(), options, replay, None)
        };
        let ended = match what.as_str() {
            "view" => view(None),
            // After the first frame and before anything asks for input, which `run` does at once.
            "input" => on_screen(|terminal| {
                terminal.draw(|f| f.render_widget("view", f.area()))?;
                gone();
                // Linux finds no terminal to read from here. macOS still opens it and would then
                // read for ever, so there the error is made.
                if cfg!(target_os = "linux") {
                    event::poll(Duration::ZERO)?;
                }
                Err(io::Error::other("no input"))
            }),
            "close" => on_screen(|terminal| {
                terminal.draw(|f| f.render_widget("view", f.area()))?;
                gone();
                Ok(())
            }),
            "draw" => view(Some(Box::new(|_, _| {
                gone();
                Ok(false)
            }))),
            "panic" => view(Some(Box::new(|_, _| {
                gone();
                panic!("simulated panic");
            }))),
            "report" => view(Some(Box::new(|_, _| panic!("simulated panic")))),
            _ => unreachable!("{what}"),
        };
        std::process::exit(if ended.is_ok() { DONE } else { FAILED });
    }

    fn view(what: &str) -> (Child, File) {
        let test = "maedeup::terminal::tests::child_with_the_read_only_view";
        // The cursor is hidden after the first frame.
        at_a_terminal(test, &[(CHILD, what)], HIDE)
    }

    /// This test with a screen at a terminal of its own, once it wrote `mark`, and that terminal.
    pub(in crate::maedeup) fn at_a_terminal(
        test: &str,
        vars: &[(&str, &str)],
        mark: &[u8],
    ) -> (Child, File) {
        let terminal = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        // Another test may start a program meanwhile, which must not keep this terminal open.
        rustix::io::fcntl_setfd(&terminal, rustix::io::FdFlags::CLOEXEC).unwrap();
        grantpt(&terminal).unwrap();
        unlockpt(&terminal).unwrap();
        let name = ptsname(&terminal, Vec::new()).unwrap();
        let end = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(OpenptFlags::NOCTTY.bits() as i32)
            .open(std::ffi::OsStr::from_bytes(name.as_bytes()))
            .unwrap();
        let end = || Stdio::from(end.try_clone().unwrap());
        let child = Command::new(env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .envs(vars.iter().copied())
            .stdin(end())
            .stdout(end())
            .stderr(end())
            .spawn()
            .unwrap();
        let mut terminal = File::from(terminal);
        let seen = read_to(&mut terminal, mark);
        assert!(seen.windows(UP.len()).any(|w| w == UP));
        (child, terminal)
    }

    pub(in crate::maedeup) fn read_to(terminal: &mut File, mark: &[u8]) -> Vec<u8> {
        let (mut seen, mut byte) = (Vec::new(), [0]);
        while !seen.ends_with(mark) {
            terminal.read_exact(&mut byte).unwrap();
            seen.push(byte[0]);
        }
        seen
    }

    const UP: &[u8] = b"\x1b[?1049h";
    pub(in crate::maedeup) const HIDE: &[u8] = b"\x1b[?25l";

    pub(in crate::maedeup) fn signal(child: &Child, name: &str) {
        let kill = [format!("-{name}"), child.id().to_string()];
        assert!(Command::new("kill").args(kill).status().unwrap().success());
    }

    /// Wait for the end without waiting for ever.
    pub(in crate::maedeup) fn end(mut child: Child) -> Option<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    #[test]
    fn a_signal_ends_the_read_only_view_with_the_cursor_shown() {
        for (name, number) in [("HUP", 1), ("INT", 2), ("TERM", 15)] {
            let (child, mut terminal) = view("view");
            signal(&child, name);
            let mut after = Vec::new();
            // Linux reports the end of the other side as an error.
            let _ = terminal.read_to_end(&mut after);
            let after = String::from_utf8_lossy(&after);
            let ended = end(child).expect(name);
            assert_eq!(ended.signal(), Some(number), "{name} {after:?}");
            let last = |mode| after.rfind(mode);
            assert!(last("\x1b[?1049l").is_some(), "{name} {after:?}");
            assert!(last("\x1b[?25h") > last("\x1b[?25l"), "{name} {after:?}");
        }
    }

    /// Closing the window takes the terminal away first, so nothing can be written any more.
    #[test]
    fn a_closed_terminal_ends_the_read_only_view_by_its_signal() {
        let (child, mut terminal) = view("view");
        // The frame that answers a key says that the view reads its input by now.
        terminal.write_all(b"z").unwrap();
        read_to(&mut terminal, HIDE);
        drop(terminal);
        signal(&child, "HUP");
        let ended = end(child).expect("still open");
        assert_eq!(ended.signal(), Some(1), "{ended}");
    }

    /// Whatever the view does when its terminal goes away, it ends as it would have otherwise.
    #[test]
    fn a_lost_terminal_does_not_abort_the_read_only_view() {
        // A test program ends with 101 after a panic, as `main` does.
        let ends = [
            ("input", FAILED),
            ("draw", FAILED),
            ("close", DONE),
            ("panic", 101),
        ];
        let ended = ends.map(|(what, _)| {
            let (child, mut terminal) = view(what);
            read_to(&mut terminal, READY);
            drop(terminal);
            let ended = end(child).expect(what);
            (what, ended.code(), ended.signal())
        });
        assert_eq!(ended, ends.map(|(what, code)| (what, Some(code), None)));
    }

    #[test]
    fn a_panic_of_the_read_only_view_is_reported_on_the_normal_screen() {
        let (child, mut terminal) = view("report");
        let mut after = Vec::new();
        let _ = terminal.read_to_end(&mut after);
        let after = String::from_utf8_lossy(&after);
        assert_eq!(end(child).expect("still open").code(), Some(101));
        let left = after.find("\x1b[?1049l").expect("the view is left");
        let shown = after.rfind("\x1b[?25h");
        let said = after.find("simulated panic").expect("the reason is there");
        assert!(left < said && shown < Some(said), "{after:?}");
        assert!(shown > after.rfind("\x1b[?25l"), "{after:?}");
        assert!(!after[said..].contains("\x1b["), "{after:?}");
    }

    #[test]
    fn the_question_about_notifications_is_asked_once_and_only_where_that_can_be_kept() {
        let home = tempfile::tempdir().unwrap();
        let saved = |home: Option<&Path>| Saved {
            home: home.map(Path::to_owned),
            original: None,
            initial: Preferences::default(),
        };
        assert!(saved(Some(home.path())).may_ask());
        saved(Some(home.path())).note_asked();
        assert!(!saved(Some(home.path())).may_ask());
        assert!(!saved(None).may_ask());
        // The display preferences are read as before.
        let path = config_path(home.path(), false).unwrap();
        assert_eq!(read_config(&path).unwrap(), None);
    }

    #[test]
    fn save_is_private_and_preserves_an_external_edit_or_symlink() -> io::Result<()> {
        let home = env::temp_dir().join(format!("maedeup-config-test-{}", std::process::id()));
        fs::create_dir(&home)?;
        let path = config_path(&home, false)?;
        assert!(!home.join(".config").exists());
        let prefs = Preferences::default();
        save_config(&home, None, prefs)?;
        let original = read_config(&path)?.unwrap();
        assert_eq!(Preferences::from_json(&original), Ok(prefs));
        for file in [&path, path.parent().unwrap(), &home.join(".config")] {
            assert_eq!(file.metadata()?.permissions().mode() & 0o077, 0);
        }
        fs::write(&path, "changed")?;
        assert!(save_config(&home, Some(&original), prefs).is_err());
        assert_eq!(fs::read_to_string(&path)?, "changed");

        let other = home.join("other.json");
        fs::rename(&path, &other)?;
        symlink(&other, &path)?;
        assert!(read_config(&path).is_err());
        assert!(save_config(&home, None, prefs).is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(&other)?, "changed");
        fs::remove_dir_all(home)
    }
}

#[cfg(test)]
mod screen_tests {
    use super::*;
    use ratatui::{
        backend::{ClearType, WindowSize},
        buffer::Cell,
        layout::Position,
    };

    /// A terminal that never says where its cursor is, with something already on it.
    struct Silent(TestBackend);

    fn sure<T>(result: Result<T, std::convert::Infallible>) -> io::Result<T> {
        Ok(result.unwrap())
    }

    impl Backend for Silent {
        type Error = io::Error;

        fn draw<'a, I: Iterator<Item = (u16, u16, &'a Cell)>>(&mut self, i: I) -> io::Result<()> {
            sure(self.0.draw(i))
        }
        fn hide_cursor(&mut self) -> io::Result<()> {
            sure(self.0.hide_cursor())
        }
        fn show_cursor(&mut self) -> io::Result<()> {
            sure(self.0.show_cursor())
        }
        fn get_cursor_position(&mut self) -> io::Result<Position> {
            Err(io::Error::other("asked for the cursor"))
        }
        fn set_cursor_position<P: Into<Position>>(&mut self, at: P) -> io::Result<()> {
            sure(self.0.set_cursor_position(at))
        }
        fn clear(&mut self) -> io::Result<()> {
            sure(self.0.clear())
        }
        fn clear_region(&mut self, kind: ClearType) -> io::Result<()> {
            sure(self.0.clear_region(kind))
        }
        fn size(&self) -> io::Result<Size> {
            sure(self.0.size())
        }
        fn window_size(&mut self) -> io::Result<WindowSize> {
            sure(self.0.window_size())
        }
        fn flush(&mut self) -> io::Result<()> {
            sure(self.0.flush())
        }
    }

    #[test]
    fn the_first_screen_is_blank_without_asking_for_the_cursor() {
        let mut terminal = blank(Silent(TestBackend::with_lines(["old", "old"]))).unwrap();
        terminal.backend().0.assert_buffer_lines(["   ", "   "]);
        // The first frame reaches a screen that holds nothing else.
        let draw = |f: &mut ratatui::Frame| f.render_widget("new", f.area());
        terminal.draw(draw).unwrap();
        terminal.backend().0.assert_buffer_lines(["new", "   "]);
    }
}
