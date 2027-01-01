//! Search the local command table only. Labels and search terms are never dispatched.
use super::editor::Editor;
use crossterm::event::{KeyCode, KeyEvent};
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

/// The command without a page of its own, and the log, which only an open attempt has.
pub(crate) const MISSING_PAGES: [Command; 2] = [Messages, RawLog];

impl Command {
    /// The key that does the same on the home.
    pub(crate) fn key(self) -> char {
        COMMANDS.iter().find(|v| v.0 == self).map_or('\0', |v| v.1)
    }
}

pub(crate) fn shortcut(key: char) -> Option<Command> {
    COMMANDS.iter().find(|v| v.1 == key).map(|v| v.0)
}

#[derive(Default)]
pub struct Palette {
    pub(super) query: Editor,
    pub(super) index: usize,
    hidden: &'static [Command],
}

impl Palette {
    /// A list that leaves out what cannot be run now.
    pub(crate) fn without(hidden: &'static [Command]) -> Self {
        Self {
            hidden,
            ..Self::default()
        }
    }

    /// Add words to the search. They are never run.
    pub(crate) fn paste(&mut self, text: &str) {
        let _ = self.query.insert_paste(text, false);
        self.index = 0;
    }

    pub(crate) fn selected(&self) -> Option<Command> {
        self.results().nth(self.index)
    }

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
            .filter(|(command, ..)| !self.hidden.contains(command))
            .filter_map(move |&(command, _, terms)| terms.contains(&query).then_some(command))
    }

    pub(crate) fn navigate(&mut self, key: KeyCode) {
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
                let before = self.query.text().len();
                self.query.key(key, 1);
                if self.query.text().len() == before {
                    self.index
                } else {
                    0
                }
            }
        };
    }

    /// An editing key of a terminal. The choice stays while the words do.
    pub(crate) fn chord(&mut self, key: KeyEvent) {
        let before = self.query.text().to_owned();
        if self.query.chord(key) && self.query.text() != before {
            self.index = 0;
        }
    }
}
