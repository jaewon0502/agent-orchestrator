//! Offline design preview and read-only views of the official mock scenarios.
use orch_mock::{MockEngine, scenario_names};
use orch_tui::{link::EngineLink, maedeup::Maedeup};
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    text::Span,
};
use std::{
    env,
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

const HELP: &str = "cargo run --locked -p orch-tui --example maedeup -- [옵션]
  --scenario home_running   공식 모의 시나리오의 첫 상태를 읽기 전용으로 표시
  --still                   고리 애니메이션을 끈 채 시작
  --dump 100x30             지정한 열과 행으로 홈을 한 번 출력하고 종료
  -h, --help                도움말
기본 화면은 예시 데이터로 동작합니다. Enter로 시작하고 ?로 조작법을 확인하세요.";

fn dimensions(value: &str) -> Option<(u16, u16)> {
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
        writeln!(out, "{}", row.trim_end())?;
    }
    Ok(())
}

fn run(mut ui: Maedeup) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "터미널에서 실행하거나 --dump 100x30을 사용하세요.",
        ));
    }
    let start = Instant::now();
    let tick = || (start.elapsed().as_millis() / 100) as u64;
    ratatui::run(|terminal| {
        loop {
            ui.set_tick(tick());
            terminal.draw(|f| f.render_widget(&ui, f.area()))?;
            if ui.moving() && !event::poll(Duration::from_millis(100))? {
                continue;
            }
            // Idle screens block until input or resize. Stamp actions at input time.
            if let Event::Key(key) = event::read()? {
                ui.set_tick(tick());
                if ui.key(key) {
                    return Ok(());
                }
            }
        }
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let (mut scenario, mut size, mut still) = (None, None, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--still" => still = true,
            "--scenario" if scenario.is_none() => {
                let name = args.next().ok_or("시나리오 이름이 필요합니다.")?;
                if !scenario_names()?.contains(&name) {
                    return Err("home_running 같은 공식 시나리오 이름을 지정하세요.".into());
                }
                scenario = Some(name);
            }
            "--dump" if size.is_none() => {
                size = Some(
                    args.next()
                        .as_deref()
                        .and_then(dimensions)
                        .ok_or("1x1부터 500x200까지 100x30 형식으로 지정하세요.")?,
                );
            }
            _ => return Err(HELP.into()),
        }
    }
    let mut ui = if let Some(name) = scenario {
        let mut link = EngineLink::new(MockEngine::load(&name)?);
        link.connect()
            .map_err(|e| format!("모의 상태를 읽을 수 없습니다 ({e:?})."))?;
        Maedeup::from_snapshot(link.snapshot())
    } else {
        Maedeup::demo()
    };
    if still {
        ui.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    }
    match size {
        Some(size) => dump(ui, size)?,
        None => run(ui)?,
    }
    Ok(())
}
