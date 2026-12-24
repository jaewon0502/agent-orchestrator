//! Try the operating screen on a Mock scenario. No engine, account or file is touched.
use orch_mock::MockEngine;
use orch_tui::{
    link::EngineLink,
    maedeup::{operate, terminal::Options},
};
use std::env;

const HELP: &str = "cargo run --locked -p orch-tui --example operate -- [시나리오] [초]
  s0_three_questions 5   질문 세 개에 답하기 (기본값)
  s1_web 7               설계안 확인하고 확정하기
  s1_violations 7        고쳐야 할 항목이 있는 설계안";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let name = args.next().unwrap_or_else(|| "s0_three_questions".into());
    if name.starts_with('-') {
        println!("{HELP}");
        return Ok(());
    }
    let seconds: f64 = args.next().map_or(Ok(7.0), |s| s.parse())?;
    // Report a wrong name before the terminal changes.
    MockEngine::load(&name)?.advance(seconds)?;
    operate::run(
        move || {
            let mut mock =
                MockEngine::load(&name).map_err(|_| orch_tui::link::LinkError::Offline)?;
            mock.advance(seconds)
                .map_err(|_| orch_tui::link::LinkError::Offline)?;
            let mut link = EngineLink::new(mock);
            link.connect()?;
            link.watch_foreground(|_| Ok(()))
        },
        Options {
            no_save: true,
            ..Options::default()
        },
        None,
    )?;
    Ok(())
}
