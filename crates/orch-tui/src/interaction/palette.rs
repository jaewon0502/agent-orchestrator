//! Search the local command table only. Labels and search terms are never dispatched.
use super::editor::Editor;
use crossterm::event::KeyCode;
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    StopMenu,
    PauseResume,
    Goals,
    Messages,
    Orchestration,
    Events,
    Settings,
    Briefings,
    UndoMerge,
    Quit,
    Help,
    Input,
    ToggleMouse,
    RawLog,
}

use Command::*;

// The same mapping supplies both navigation shortcuts and palette results.
// The emergency stop is a distinct key, never a match on pasted text.
const COMMANDS: &[(Command, char, &str)] = &[
    (StopMenu, 's', "멈추기 정지 stop"),
    (PauseResume, 'p', "일시정지 재개 pause resume"),
    (Goals, 'g', "목표 goals"),
    (Messages, 'm', "지휘관 메시지함 messages"),
    (Orchestration, 'w', "실행 구성 모델 orchestration models"),
    (Events, 'e', "이벤트 시도 로그 events"),
    (Settings, 'o', "설정 settings"),
    (Briefings, 'b', "지난 요약 briefings"),
    (UndoMerge, 'u', "마지막 병합 되돌리기 undo merge"),
    (Quit, 'q', "나가기 종료 quit"),
    (Help, '?', "도움말 help"),
    (Input, '/', "입력 input"),
    (ToggleMouse, '\x14', "마우스 켜기 끄기 mouse ctrl+t"),
    (RawLog, 'r', "원본 로그 raw log"),
];

pub(super) fn shortcut(key: char) -> Option<Command> {
    COMMANDS.iter().find(|v| v.1 == key).map(|v| v.0)
}

#[derive(Default)]
pub struct Palette {
    pub(super) query: Editor,
    pub(super) index: usize,
}

impl Palette {
    pub fn query(&self) -> &Editor {
        &self.query
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn results(&self) -> impl Iterator<Item = Command> {
        let query = self
            .query
            .text()
            .trim()
            .nfc()
            .collect::<String>()
            .to_ascii_lowercase();
        COMMANDS
            .iter()
            .filter_map(move |&(command, _, terms)| terms.contains(&query).then_some(command))
    }

    pub(super) fn navigate(&mut self, key: KeyCode) {
        let last = self.results().count().saturating_sub(1);
        self.index = match key {
            KeyCode::Up | KeyCode::BackTab => self.index.checked_sub(1).unwrap_or(last),
            KeyCode::Down | KeyCode::Tab => {
                if self.index >= last {
                    0
                } else {
                    self.index + 1
                }
            }
            KeyCode::PageUp => 0,
            KeyCode::PageDown => last,
            _ => {
                self.query.key(key, 1);
                0
            }
        };
    }
}
