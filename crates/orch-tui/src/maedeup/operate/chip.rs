//! A long paste in an input shows as one chip (DESIGN.md §26.10). The input keeps the whole text;
//! only what is drawn is short.
use super::{Operate, T};
use crate::interaction::editor::Editor;
use orch_contract::Locale;
use std::{io, ops::Range, time::Instant};

/// The text as it is drawn: each paste as its label.
pub(super) struct Folded {
    pub text: String,
    /// Where each label is, and whether a secret was masked in its paste.
    pub labels: Vec<(Range<usize>, bool)>,
    /// The same places in the text of the input.
    sources: Vec<Range<usize>>,
}

fn size(bytes: usize) -> String {
    if bytes < 1000 {
        format!("{bytes}B")
    } else {
        format!("{:.1}KB", bytes as f64 / 1000.0)
    }
}

impl Folded {
    pub fn new(l: Locale, editor: &Editor) -> Self {
        let mut folded = Self {
            text: String::new(),
            labels: Vec::new(),
            sources: Vec::new(),
        };
        let mut from = 0;
        for chip in editor.chips() {
            folded.text.push_str(&editor.text()[from..chip.bytes.start]);
            let start = folded.text.len();
            folded.text.push_str(&T::Chip.fill(
                l,
                &[
                    ("lines", &chip.lines.to_string()),
                    ("size", &size(chip.bytes.len())),
                ],
            ));
            let label = start..folded.text.len();
            folded.labels.push((label, chip.redacted));
            folded.sources.push(chip.bytes.clone());
            from = chip.bytes.end;
        }
        folded.text.push_str(&editor.text()[from..]);
        folded
    }

    /// Where a place in the input is drawn. One inside a paste is drawn after its label.
    pub fn shown(&self, at: usize) -> usize {
        let mut moved = at;
        for ((label, _), source) in self.labels.iter().zip(&self.sources) {
            if at <= source.start {
                break;
            }
            if at < source.end {
                return label.end;
            }
            moved = label.end + (at - source.end);
        }
        moved
    }

    /// The place in the input of a place that is drawn. A label leads to the end of its paste.
    pub fn source(&self, at: usize) -> usize {
        let mut moved = at;
        for ((label, _), source) in self.labels.iter().zip(&self.sources) {
            if at <= label.start {
                break;
            }
            if at < label.end {
                return source.end;
            }
            moved = source.end + (at - label.end);
        }
        moved
    }

    /// The part of the input behind a part that is drawn. A label that is touched stands for its
    /// whole paste.
    pub fn behind(&self, shown: Range<usize>) -> Range<usize> {
        let mut pairs = self.labels.iter().zip(&self.sources);
        let within = |label: &Range<usize>| label.start < shown.start && shown.start < label.end;
        let start = pairs
            .find(|((label, _), _)| within(label))
            .map_or_else(|| self.source(shown.start), |(_, source)| source.start);
        start..self.source(shown.end)
    }
}

impl Operate {
    /// The paste that the person wants to change. The terminal loop runs the editor on it, and
    /// hands its result to [`Self::paste_edited`].
    pub fn take_paste(&mut self) -> Option<String> {
        let range = self.editing.as_ref()?.clone();
        let draft = self.draft.get_mut().as_ref()?;
        draft.editor.text().get(range).map(str::to_owned)
    }

    pub(super) fn edit_paste(&mut self) {
        if self.sent.is_none()
            && let Some(draft) = self.draft.get_mut()
        {
            self.editing = draft.editor.current_paste();
        }
    }

    /// `None` is an editor that ended without a saved text.
    pub fn paste_edited(&mut self, saved: io::Result<Option<String>>, now: Instant) {
        let (Some(range), Some(draft)) = (self.editing.take(), self.draft.get_mut()) else {
            return;
        };
        let told = match saved {
            Ok(Some(text)) => match draft.editor.edit_paste(range, &text) {
                Ok((_, masked)) => masked.then_some(T::Masked),
                Err(()) => Some(T::TooLong),
            },
            Ok(None) => Some(T::EditorCancelled),
            Err(e) if e.kind() == io::ErrorKind::FileTooLarge => Some(T::TooLong),
            Err(_) => Some(T::EditorFailed),
        };
        self.notice = None;
        if let Some(text) = told {
            self.tell(text);
        }
        self.repaint(now);
    }
}
