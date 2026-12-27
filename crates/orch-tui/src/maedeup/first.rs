//! The first-run page (DESIGN.md §23.1): what is on this computer, who gets which work and what
//! will be made, before any of it is. It draws and takes keys; the program that opens it looks
//! at the machine, runs a CLI's own login and starts the manager.
use super::{
    mapping::{notice, plain},
    operate::SETTLE,
    terminal::blank,
    theme::*,
};
use crate::{i18n::ScreenText as T, input::dubeolsik, interaction::terminal::Terminal as Modes};
use orch_contract::{CliDetect, DetectReport, JudgeDiversity, Locale, LoginState};
use ratatui::{
    backend::CrosstermBackend,
    buffer::Buffer,
    crossterm::{
        event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
        terminal::size,
    },
    layout::Rect,
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};
use std::{
    cell::Cell,
    io::{self, IsTerminal},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

/// The smallest terminal the page is drawn on.
const MIN: (u16, u16) = (48, 15);

/// What the page asks of the program that opens it.
pub trait Setup {
    type Found: Send + 'static;
    type Done;
    /// The CLIs the person left out before. The page opens without them and says so, and the
    /// person can take them back there. One that is not on this computer stays in `left_out`.
    fn left_out(&self) -> Vec<String> {
        Vec::new()
    }
    /// A look at the machine. It takes seconds, so it runs on a thread of its own.
    fn look(&self) -> impl FnOnce() -> Self::Found + Send + 'static;
    /// What was found, with the settings a start makes without the CLIs in `left_out`.
    fn report(&self, found: &Self::Found, left_out: &[String]) -> DetectReport;
    /// The CLI's own login, on the terminal the person types in.
    fn login(&self, harness: &str);
    fn start(&self, found: &Self::Found, left_out: &[String]) -> Self::Done;
}

/// The folders a start makes or registers, as shown.
pub struct Places {
    pub state: String,
    pub config: String,
    pub folder: String,
}

/// Whether the page can be drawn here. Where it cannot, a question in plain text does its work.
pub fn fits() -> bool {
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && std::env::var("TERM").is_ok_and(|t| !t.is_empty() && t != "dumb")
        && size().is_ok_and(|(w, h)| w >= MIN.0 && h >= MIN.1)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Act {
    Leave,
    Look,
    Propose,
    Login(String),
    Start,
}

struct Page {
    locale: Locale,
    places: Places,
    /// `None` while the machine is looked at.
    report: Option<DetectReport>,
    starting: bool,
    choosing: bool,
    row: usize,
    left_out: Vec<String>,
    scroll: Cell<u16>,
    /// When what Enter does last changed, or the last Enter came.
    since: Instant,
}

fn usable(cli: &CliDetect) -> bool {
    cli.adapter == "available"
}

impl Page {
    /// Whether a login of this CLI would help: a CLI that is left out needs none.
    fn needs_login(&self, cli: &CliDetect) -> bool {
        usable(cli)
            && !self.left_out.contains(&cli.harness)
            && !matches!(cli.login, LoginState::Ok | LoginState::NotNeeded)
    }

    fn new(locale: Locale, places: Places) -> Self {
        Self {
            locale,
            places,
            report: None,
            starting: false,
            choosing: false,
            row: 0,
            left_out: Vec::new(),
            scroll: Cell::new(0),
            since: Instant::now(),
        }
    }

    fn show(&mut self, report: DetectReport, now: Instant) {
        self.report = Some(report);
        self.since = now;
    }

    /// Something a start cannot go on without. A missing login is not: the home opens and says
    /// that no route exists.
    fn blocked(report: &DetectReport) -> bool {
        report.blockers.iter().any(|b| b.code != "no_route")
    }

    /// The CLI whose login `l` opens: the chosen one, or the first that needs it.
    fn next_login<'a>(&self, report: &'a DetectReport) -> Option<&'a CliDetect> {
        let chosen = report.clis.get(self.row).filter(|c| self.needs_login(c));
        chosen.or_else(|| report.clis.iter().find(|c| self.needs_login(c)))
    }

    /// What a key asks for, once the page itself took it.
    fn key(&mut self, key: KeyEvent, now: Instant) -> Option<Act> {
        use KeyCode::{Char, Down, Enter, Esc, PageDown, PageUp, Up};
        let code = match key.code {
            Char(c) => Char(dubeolsik(c).unwrap_or(c)),
            code => code,
        };
        if key.kind == KeyEventKind::Repeat && !matches!(code, Up | Down | PageUp | PageDown) {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return matches!(code, Char('c' | 'd')).then_some(Act::Leave);
        }
        // Many terminals report a held key as one press after another.
        if code == Enter && now.duration_since(std::mem::replace(&mut self.since, now)) < SETTLE {
            return None;
        }
        let leaves = matches!(code, Esc | Char('q'));
        let Some(report) = &self.report else {
            return leaves.then_some(Act::Leave);
        };
        let selected = report.clis.get(self.row);
        match code {
            Up => self.row = self.row.saturating_sub(1),
            Down => self.row = (self.row + 1).min(report.clis.len().saturating_sub(1)),
            PageUp => self.scroll.set(self.scroll.get().saturating_sub(5)),
            PageDown => self.scroll.set(self.scroll.get().saturating_add(5)),
            Char(' ') if self.choosing => {
                let harness = &selected.filter(|c| usable(c))?.harness;
                if self.left_out.contains(harness) {
                    self.left_out.retain(|out| out != harness);
                } else {
                    self.left_out.push(harness.clone());
                }
                return Some(Act::Propose);
            }
            Esc | Enter | Char('o' | 'q') if self.choosing => {
                self.choosing = false;
                self.since = now;
            }
            _ if self.choosing => {}
            _ if leaves => return Some(Act::Leave),
            Char('r') => return Some(Act::Look),
            Char('l') => {
                return Some(Act::Login(self.next_login(report)?.harness.clone()));
            }
            _ if Self::blocked(report) => {}
            Char('o') => self.choosing = true,
            Enter => return Some(Act::Start),
            _ => {}
        }
        None
    }

    fn found(&self, report: &DetectReport, out: &mut Vec<Line<'static>>) {
        let l = self.locale;
        let next = self.next_login(report).filter(|_| !self.choosing);
        for (i, cli) in report.clis.iter().enumerate() {
            let left_out = self.left_out.contains(&cli.harness);
            let (state, color) = match cli.login {
                _ if !usable(cli) => (T::FirstNotYet, MUTED),
                _ if left_out => (T::FirstLeftOut, MUTED),
                LoginState::Ok | LoginState::NotNeeded => (T::FirstLoggedIn, GEMINI),
                LoginState::Missing => (T::FirstLoginNeeded, GOLD),
                _ => (T::FirstLoginUnknown, GOLD),
            };
            let mark = if i == self.row { "▸" } else { " " };
            let tick = match (self.choosing, usable(cli), left_out) {
                (false, ..) | (_, false, _) => "",
                (_, _, true) => "[ ] ",
                (..) => "[x] ",
            };
            let version = cli.version.as_deref().unwrap_or("-");
            out.push(Line::from(vec![
                span(format!("{mark} {tick}"), GOLD),
                span(
                    format!("{:<9} {:<12} ", plain(&cli.harness), plain(version)),
                    if i == self.row { WHITE } else { TEXT },
                ),
                span(state.text(l), color),
                span(
                    if next.is_some_and(|c| c.harness == cli.harness) {
                        " · l"
                    } else {
                        ""
                    },
                    GOLD,
                ),
            ]));
        }
    }

    fn roles(&self, report: &DetectReport, out: &mut Vec<Line<'static>>) {
        let l = self.locale;
        let proposal = &report.proposal;
        let mut head = vec![span(T::FirstRoles.text(l), MUTED)];
        let judged = match proposal.judge_diversity {
            JudgeDiversity::CrossVendor => Some((T::FirstCross, GEMINI)),
            JudgeDiversity::SameVendorDiffModel => Some((T::FirstSameVendor, GOLD)),
            JudgeDiversity::SingleModel => Some((T::JudgeSingle, RED)),
            _ => None,
        };
        if let Some((text, color)) = judged {
            head.extend([span("  ", MUTED), badge(text.text(l), color)]);
        }
        out.push(Line::from(head));
        for route in &proposal.routes {
            let role = match route.role.as_str() {
                "plan" => T::FirstPlan.text(l),
                "test" => T::FirstTest.text(l),
                "build" => T::FirstBuild.text(l),
                "verify" => T::FirstVerify.text(l),
                "chore" => T::FirstChore.text(l),
                other => other,
            };
            // `harness.route.alias.effort`, as the control files name it.
            let who = route.offering_ids.iter().map(|id| {
                let mut parts = id.split('.');
                let harness = parts.next().unwrap_or_default();
                format!("{harness} {}", parts.nth(1).unwrap_or_default())
            });
            let who = who.collect::<Vec<_>>().join(" → ");
            out.push(Line::from(vec![
                span(format!("  {}  ", plain(role)), MUTED),
                span(plain(&who), TEXT),
            ]));
        }
        if proposal.routes.is_empty() {
            out.push(Line::from(span(
                format!("  {}", T::FirstNoRoles.text(l)),
                GOLD,
            )));
        }
        for warning in &proposal.warnings {
            out.push(Line::from(span(format!("  {}", notice(l, warning)), GOLD)));
        }
    }

    fn lines(&self) -> (Vec<Line<'static>>, T) {
        let l = self.locale;
        let mut out = Vec::new();
        let Some(report) = self.report.as_ref().filter(|_| !self.starting) else {
            let (text, keys) = if self.starting {
                (T::FirstStarting, T::FirstWait)
            } else {
                (T::FirstLooking, T::FirstKeysLook)
            };
            out.push(Line::from(span(text.text(l), WHITE)));
            return (out, keys);
        };
        let title = |text: T| Line::from(span(text.text(l), MUTED));
        out.push(title(if self.choosing {
            T::FirstChoose
        } else {
            T::FirstFound
        }));
        self.found(report, &mut out);
        out.push(Line::default());
        if Self::blocked(report) {
            out.push(title(T::FirstFix));
            for blocker in &report.blockers {
                out.push(Line::from(span(
                    format!("  {}", notice(l, &blocker.message)),
                    RED,
                )));
                out.push(Line::from(span(
                    format!("  {}", notice(l, &blocker.fix)),
                    TEXT,
                )));
            }
            return (out, T::FirstKeysFix);
        }
        self.roles(report, &mut out);
        out.push(Line::default());
        if self.choosing {
            out.push(Line::from(span(T::FirstChooseNote.text(l), MUTED)));
            return (out, T::FirstKeysChoose);
        }
        out.push(title(T::FirstMakes));
        for (name, path) in [
            (T::FirstState, &self.places.state),
            (T::FirstConfig, &self.places.config),
            (T::FirstFolder, &self.places.folder),
        ] {
            out.push(Line::from(vec![
                span(format!("  {}  ", name.text(l)), MUTED),
                span(plain(path), TEXT),
            ]));
        }
        out.push(Line::from(span(T::FirstPython.text(l), MUTED)));
        let login = self.next_login(report).is_some();
        let keys = match (report.proposal.routes.is_empty(), login) {
            (true, true) => T::FirstKeysNoRoute,
            (true, false) => T::FirstKeysNoCli,
            (false, true) => T::FirstKeys,
            (false, false) => T::FirstKeysReady,
        };
        (out, keys)
    }
}

impl Widget for &Page {
    fn render(self, r: Rect, b: &mut Buffer) {
        let l = self.locale;
        background(r, b);
        line(b, r, 0, format!(" {}", T::FirstTitle.text(l)), WHITE);
        let (lines, keys) = self.lines();
        let logins = self.report.iter().flat_map(|r| &r.clis);
        let pick = if !self.choosing
            && !self.starting
            && logins.filter(|c| self.needs_login(c)).count() > 1
        {
            format!("{} · ", T::FirstKeysPick.text(l))
        } else {
            String::new()
        };
        let keys = format!("{pick}{}", keys.text(l));
        let foot = Paragraph::new(span(keys, GOLD)).wrap(Wrap { trim: true });
        let height = foot.line_count(r.width).clamp(1, 3) as u16;
        foot.render(
            area(r, 0, r.height.saturating_sub(height), r.width, height),
            b,
        );
        let body = area(
            r,
            1,
            2,
            r.width.saturating_sub(2),
            r.height.saturating_sub(height + 3),
        );
        let text = Paragraph::new(lines).wrap(Wrap { trim: false });
        let count = u16::try_from(text.line_count(body.width)).unwrap_or(u16::MAX);
        // What says that there is more has a row of its own.
        let more = u16::from(count > body.height).min(body.height);
        let shown = area(body, 0, 0, body.width, body.height - more);
        let last = count.saturating_sub(shown.height);
        self.scroll.set(self.scroll.get().min(last));
        text.scroll((self.scroll.get(), 0)).render(shown, b);
        if self.scroll.get() < last {
            line(
                b,
                body,
                body.height.saturating_sub(1),
                T::FirstMore.text(l),
                GOLD,
            );
        }
    }
}

fn look<S: Setup>(setup: &S) -> Receiver<S::Found> {
    let (sent, found) = mpsc::channel();
    let look = setup.look();
    // Left early, the page does not wait for it.
    thread::spawn(move || sent.send(look()));
    found
}

/// Show the page until the person starts or leaves. `None`: they left, and nothing was made.
///
/// # Errors
/// The terminal cannot be drawn on, or the look at the machine broke off.
pub fn open<S: Setup>(setup: &S, locale: Locale, places: Places) -> io::Result<Option<S::Done>> {
    let mut modes = Modes::enter(false)?;
    let mut terminal = blank(CrosstermBackend::new(io::stdout()))?;
    let mut page = Page::new(locale, places);
    page.left_out = setup.left_out();
    let mut looking = look(setup);
    let mut found = None;
    let done = loop {
        if found.is_none() {
            match looking.try_recv() {
                Ok(seen) => {
                    page.show(setup.report(&seen, &page.left_out), Instant::now());
                    found = Some(seen);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::other("the look at the machine broke off"));
                }
            }
        }
        terminal.draw(|f| f.render_widget(&page, f.area()))?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let act = match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => page.key(key, Instant::now()),
            _ => None,
        };
        match (act, &found) {
            (None, _) => continue,
            (Some(Act::Leave), _) => break None,
            (Some(Act::Propose), Some(found)) => {
                page.report = Some(setup.report(found, &page.left_out));
                continue;
            }
            (Some(Act::Start), Some(found)) => {
                page.starting = true;
                terminal.draw(|f| f.render_widget(&page, f.area()))?;
                break Some(setup.start(found, &page.left_out));
            }
            (Some(Act::Login(harness)), _) => {
                modes.safe_suspend(|| {
                    setup.login(&harness);
                    Ok(())
                })?;
                terminal = blank(CrosstermBackend::new(io::stdout()))?;
                drain()?;
            }
            (Some(_), _) => {}
        }
        (page.report, found, looking) = (None, None, look(setup));
    };
    // Keys pressed while it started are not meant for the home that opens next.
    drain()?;
    modes.restore()?;
    Ok(done)
}

/// Drop the keys that were pressed for something else, such as the end of a login.
pub(super) fn drain() -> io::Result<()> {
    while event::poll(Duration::ZERO)? {
        event::read()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_client::EngineClient;
    use orch_mock::MockEngine;
    use ratatui::{Terminal, backend::TestBackend};

    /// The page with the machine of a Mock scenario.
    fn page(scenario: &str, change: impl FnOnce(&mut DetectReport)) -> Page {
        let mut mock = MockEngine::load(scenario).unwrap();
        let detect = mock.query("detect", &serde_json::json!({})).unwrap();
        let mut report = serde_json::from_value(detect).unwrap();
        change(&mut report);
        let places = Places {
            state: "/s".into(),
            config: "/c".into(),
            folder: "/w".into(),
        };
        let mut page = Page::new(Locale::Ko, places);
        page.report = Some(report);
        page
    }

    fn at(page: &mut Page, code: KeyCode, now: Instant) -> Option<Act> {
        page.key(KeyEvent::new(code, KeyModifiers::NONE), now)
    }

    /// A key once the page was there long enough to be read.
    fn press(page: &mut Page, code: KeyCode) -> Option<Act> {
        page.since -= SETTLE;
        at(page, code, page.since + SETTLE)
    }

    fn drawn(page: &Page, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let frame = terminal.draw(|f| f.render_widget(page, f.area())).unwrap();
        let cells = frame.buffer.content().iter();
        // The second cell of a wide letter is empty.
        cells
            .map(|c| c.symbol())
            .collect::<String>()
            .replace(' ', "")
    }

    fn says(page: &Page, text: T) -> bool {
        drawn(page, 120, 40).contains(&text.text(Locale::Ko).replace(' ', ""))
    }

    #[test]
    fn it_names_the_clis_the_roles_and_how_the_judge_differs() {
        let mut page = page("onboard_two_clis", |r| {
            r.proposal.routes[0].offering_ids = vec!["agy.google_plan.default.high".into()];
        });
        assert!(says(&page, T::FirstCross));
        assert!(drawn(&page, 120, 40).contains("agydefault"));
        assert!(drawn(&page, 120, 40).contains("/w"));
        for (diversity, text) in [
            (JudgeDiversity::SameVendorDiffModel, T::FirstSameVendor),
            (JudgeDiversity::CrossVendor, T::FirstCross),
            (JudgeDiversity::SingleModel, T::JudgeSingle),
        ] {
            page.report.as_mut().unwrap().proposal.judge_diversity = diversity;
            assert!(says(&page, text));
        }
        assert_eq!(press(&mut page, KeyCode::Enter), Some(Act::Start));
        assert_eq!(press(&mut page, KeyCode::Esc), Some(Act::Leave));
        // On the smallest terminal the keys stay in view and the rest can be read on to.
        let small = drawn(&page, MIN.0, MIN.1);
        assert!(small.contains(&T::FirstMore.text(Locale::Ko).replace(' ', "")));
        assert!(small.contains("Esc"));
    }

    #[test]
    fn without_a_login_it_offers_one_and_still_starts() {
        let mut page = page("onboard_two_clis", |r| {
            for cli in &mut r.clis {
                cli.login = LoginState::Missing;
            }
            r.proposal.routes.clear();
            r.blockers = page("onboard_no_cli", |_| {}).report.unwrap().blockers;
            r.blockers.truncate(1);
            r.blockers[0].code = "no_route".into();
        });
        assert!(says(&page, T::FirstNoRoles));
        assert!(says(&page, T::FirstKeysNoRoute));
        let second = page.report.as_ref().unwrap().clis[1].harness.clone();
        press(&mut page, KeyCode::Down);
        assert_eq!(
            press(&mut page, KeyCode::Char('l')),
            Some(Act::Login(second))
        );
        assert_eq!(press(&mut page, KeyCode::Enter), Some(Act::Start));
    }

    /// Nothing to log in to: the page offers no key that would do nothing.
    #[test]
    fn a_login_is_offered_only_where_one_is_missing() {
        let mut page = page("onboard_two_clis", |r| {
            r.clis.iter_mut().for_each(|c| c.login = LoginState::Ok);
        });
        assert!(says(&page, T::FirstKeysReady) && !says(&page, T::FirstKeys));
        assert_eq!(press(&mut page, KeyCode::Char('l')), None);
        let report = page.report.as_mut().unwrap();
        report.proposal.routes.clear();
        // Left out, a CLI needs no login either.
        report.clis[0].login = LoginState::Missing;
        page.left_out = report.clis.iter().map(|c| c.harness.clone()).collect();
        assert!(says(&page, T::FirstKeysNoCli) && !says(&page, T::FirstKeysNoRoute));
        assert_eq!(press(&mut page, KeyCode::Char('l')), None);
    }

    /// Two CLIs that need a login: `l` acts on one, and the page says which and how to choose.
    #[test]
    fn it_says_which_login_opens_and_how_to_choose_another() {
        let mut page = page("onboard_two_clis", |r| {
            for cli in &mut r.clis {
                cli.login = LoginState::Missing;
            }
        });
        assert_eq!(page.report.as_ref().unwrap().clis.len(), 2);
        let marks = |page: &Page| {
            let text = drawn(page, 120, 40);
            text.matches(&format!(
                "{}·l",
                T::FirstLoginNeeded.text(Locale::Ko).replace(' ', "")
            ))
            .count()
        };
        assert!(says(&page, T::FirstKeysPick));
        assert_eq!(marks(&page), 1);
        page.report.as_mut().unwrap().clis[0].login = LoginState::Ok;
        // The only one: `l` opens it whichever row is chosen.
        assert!(!says(&page, T::FirstKeysPick));
        assert_eq!(marks(&page), 1);
        press(&mut page, KeyCode::Down);
        assert_eq!(marks(&page), 1);
    }

    /// The keys are letters, and the person may have the Korean input source on.
    #[test]
    fn the_letters_work_with_the_korean_input_source() {
        let mut page = page("onboard_two_clis", |r| {
            r.clis[0].login = LoginState::Missing
        });
        let first = page.report.as_ref().unwrap().clis[0].harness.clone();
        assert_eq!(
            press(&mut page, KeyCode::Char('ㅣ')),
            Some(Act::Login(first))
        );
        assert_eq!(press(&mut page, KeyCode::Char('ㄱ')), Some(Act::Look));
        assert_eq!(press(&mut page, KeyCode::Char('ㅐ')), None);
        assert!(page.choosing);
        press(&mut page, KeyCode::Char('ㅐ'));
        assert!(!page.choosing);
        assert_eq!(press(&mut page, KeyCode::Char('ㅂ')), Some(Act::Leave));
    }

    /// A held Enter, as repeats or as presses, does one thing. So does one pressed before what
    /// was found could be read.
    #[test]
    fn one_held_enter_closes_the_settings_and_starts_nothing() {
        let mut page = page("onboard_two_clis", |_| {});
        press(&mut page, KeyCode::Char('o'));
        assert_eq!(press(&mut page, KeyCode::Enter), None);
        assert!(!page.choosing);
        let mut now = page.since;
        let mut held = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        for _ in 0..40 {
            now += Duration::from_millis(40);
            assert_eq!(page.key(held, now), None);
        }
        held.kind = KeyEventKind::Repeat;
        assert_eq!(page.key(held, now + SETTLE), None);
        assert_eq!(press(&mut page, KeyCode::Enter), Some(Act::Start));

        let report = page.report.take().unwrap();
        let now = page.since + SETTLE;
        page.show(report, now);
        assert_eq!(
            at(&mut page, KeyCode::Enter, now + Duration::from_millis(40)),
            None
        );
        assert_eq!(press(&mut page, KeyCode::Enter), Some(Act::Start));
    }

    /// The hint has a row of its own: no line of the page shows through behind it.
    #[test]
    fn more_below_does_not_cover_a_line() {
        let page = page("onboard_two_clis", |r| r.clis.push(r.clis[0].clone()));
        let mut terminal = Terminal::new(TestBackend::new(MIN.0, MIN.1)).unwrap();
        let frame = terminal.draw(|f| f.render_widget(&page, f.area())).unwrap();
        let cells: Vec<_> = frame.buffer.content().iter().map(|c| c.symbol()).collect();
        let rows = cells.chunks(usize::from(MIN.0)).map(|r| r.concat());
        let text = |t: T| t.text(Locale::Ko).replace(' ', "");
        let hint = rows
            .map(|r| r.replace(' ', ""))
            .find(|r| r.contains(&text(T::FirstMore)));
        assert_eq!(hint, Some(text(T::FirstMore)));
    }

    #[test]
    fn a_missing_program_takes_the_place_of_enter() {
        let mut page = page("onboard_no_cli", |_| {});
        assert!(says(&page, T::FirstFix));
        assert_eq!(press(&mut page, KeyCode::Enter), None);
        assert_eq!(press(&mut page, KeyCode::Char('o')), None);
        assert!(!page.choosing);
        assert_eq!(press(&mut page, KeyCode::Char('r')), Some(Act::Look));
        assert_eq!(press(&mut page, KeyCode::Esc), Some(Act::Leave));
    }

    #[test]
    fn the_settings_leave_a_cli_out_and_come_back() {
        let mut page = page("onboard_two_clis", |_| {});
        let first = page.report.as_ref().unwrap().clis[0].harness.clone();
        assert_eq!(press(&mut page, KeyCode::Char(' ')), None);
        assert_eq!(press(&mut page, KeyCode::Char('o')), None);
        assert!(says(&page, T::FirstChoose));
        assert_eq!(press(&mut page, KeyCode::Char(' ')), Some(Act::Propose));
        assert_eq!(page.left_out, [first]);
        assert!(says(&page, T::FirstLeftOut));
        assert_eq!(press(&mut page, KeyCode::Char(' ')), Some(Act::Propose));
        assert!(page.left_out.is_empty());
        // Named twice by the program that opened the page, it still comes back at once.
        let first = page.report.as_ref().unwrap().clis[0].harness.clone();
        page.left_out = vec![first.clone(), first];
        assert_eq!(press(&mut page, KeyCode::Char(' ')), Some(Act::Propose));
        assert!(page.left_out.is_empty());
        // Esc closes the settings only, and Enter there starts nothing.
        assert_eq!(press(&mut page, KeyCode::Esc), None);
        press(&mut page, KeyCode::Char('o'));
        assert_eq!(press(&mut page, KeyCode::Enter), None);
        assert_eq!(press(&mut page, KeyCode::Enter), Some(Act::Start));
    }

    #[test]
    fn nothing_but_leaving_is_taken_while_it_looks() {
        let mut page = page("onboard_two_clis", |_| {});
        page.report = None;
        assert!(says(&page, T::FirstLooking));
        for code in [KeyCode::Enter, KeyCode::Char('l'), KeyCode::Char('o')] {
            assert_eq!(press(&mut page, code), None);
        }
        let end = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(page.key(end, Instant::now()), Some(Act::Leave));
        page.starting = true;
        assert!(says(&page, T::FirstStarting));
    }

    /// How the page ends once its terminal is gone, in a process of its own.
    #[cfg(unix)]
    mod lost_terminal {
        use super::*;
        use crate::maedeup::terminal::tests::{
            DONE, FAILED, HIDE, READY, at_a_terminal, end, gone, read_to, signal,
        };
        use std::{cell::RefCell, env, io::Write, os::unix::process::ExitStatusExt, process::exit};

        const CHILD: &str = "ORCH_TEST_FIRST";
        const REPORT: &[u8] = b"a report";
        /// A CLI that was left out and is not on this computer any more.
        const GONE: &str = "gone";

        struct Machine {
            what: String,
            looks: Cell<usize>,
            /// What each report and the start were asked to leave out.
            asked: RefCell<Vec<Vec<String>>>,
        }

        /// The first CLI on the page.
        fn first() -> String {
            let report = page("onboard_two_clis", |_| {}).report.unwrap();
            report.clis[0].harness.clone()
        }

        impl Setup for Machine {
            type Found = ();
            type Done = ();

            fn left_out(&self) -> Vec<String> {
                if self.what == "left_out" {
                    vec![first(), GONE.into()]
                } else {
                    Vec::new()
                }
            }
            /// Runs on the thread of the page. The second look answers a key, after a frame.
            fn look(&self) -> impl FnOnce() + Send + 'static {
                self.looks.set(self.looks.get() + 1);
                if self.looks.get() == 2 && self.what != "left_out" {
                    gone();
                    assert!(self.what != "panic", "simulated panic");
                }
                || {}
            }
            /// The page has a report when it next asks for a key.
            fn report(&self, (): &(), left_out: &[String]) -> DetectReport {
                self.asked.borrow_mut().push(left_out.to_vec());
                // The terminal may be gone by the second one.
                let mut out = io::stdout();
                let _ = out.write_all(REPORT).and_then(|()| out.flush());
                page("onboard_two_clis", |_| {}).report.unwrap()
            }
            fn login(&self, _: &str) {}
            fn start(&self, (): &(), left_out: &[String]) {
                self.asked.borrow_mut().push(left_out.to_vec());
            }
        }

        #[test]
        fn child_with_the_page() {
            let Ok(what) = env::var(CHILD) else {
                return;
            };
            let places = page("onboard_two_clis", |_| {}).places;
            let machine = Machine {
                what,
                looks: Cell::new(0),
                asked: RefCell::default(),
            };
            let ended = open(&machine, Locale::Ko, places);
            let mut done = ended.is_ok();
            if machine.what == "left_out" {
                let (both, gone) = (vec![first(), GONE.into()], vec![GONE.to_owned()]);
                // The first report, the one after a new look, the one with the first CLI taken
                // back, and the start.
                let asked = machine.asked.into_inner();
                done &= asked == [both.clone(), both, gone.clone(), gone];
            }
            exit(if done { DONE } else { FAILED });
        }

        fn start(what: &str) -> (std::process::Child, std::fs::File) {
            let test = "maedeup::first::tests::lost_terminal::child_with_the_page";
            let (child, mut terminal) = at_a_terminal(test, &[(CHILD, what)], REPORT);
            // The frame after the report. The first one may be from before it.
            read_to(&mut terminal, HIDE);
            (child, terminal)
        }

        /// §23.1: what was left out before is out from the first report on, also after a new
        /// look, until the person takes it back. A CLI that is not here stays left out.
        #[test]
        fn what_was_left_out_before_stays_out_until_it_is_taken_back() {
            let (mut child, mut terminal) = start("left_out");
            terminal.write_all(b"r").unwrap();
            read_to(&mut terminal, REPORT);
            terminal.write_all(b"o ").unwrap();
            read_to(&mut terminal, REPORT);
            // What it draws from here on is read too: a full terminal would hold it up.
            let mut rest = terminal.try_clone().unwrap();
            thread::spawn(move || io::copy(&mut rest, &mut io::sink()));
            // Closes the settings. An Enter that comes too soon after it does nothing.
            terminal.write_all(b"q").unwrap();
            for _ in 0..100 {
                thread::sleep(2 * SETTLE);
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                let _ = terminal.write_all(b"\r");
            }
            assert_eq!(end(child).expect("still open").code(), Some(DONE));
        }

        #[test]
        fn a_lost_terminal_does_not_abort_the_page() {
            // A test program ends with 101 after a panic, as `main` does.
            for (what, code) in [("draw", FAILED), ("panic", 101)] {
                let (child, mut terminal) = start(what);
                terminal.write_all(b"r").unwrap();
                read_to(&mut terminal, READY);
                drop(terminal);
                let ended = end(child).expect(what);
                assert_eq!(ended.code(), Some(code), "{what} {ended}");
            }
        }

        #[test]
        fn a_closed_terminal_ends_the_page_by_its_signal() {
            let (child, mut terminal) = start("view");
            // It asked for input since the last frame.
            read_to(&mut terminal, HIDE);
            drop(terminal);
            signal(&child, "HUP");
            assert_eq!(end(child).expect("still open").signal(), Some(1));
        }
    }
}
