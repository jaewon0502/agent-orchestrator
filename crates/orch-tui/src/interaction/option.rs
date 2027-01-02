//! Option with an arrow from a terminal that puts Esc before the arrow (§26.8).
//!
//! An arrow is `Esc [ D`, so with Option it is `Esc Esc [ D`, and crossterm reads that as the Esc
//! key and the two letters. Esc would close the input with its text. The four bytes come at once,
//! which no hand does, so they are put together again here.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{collections::VecDeque, io, time::Duration};

/// The events that were read ahead to see whether an arrow follows Esc.
#[derive(Default)]
pub(crate) struct Keys(VecDeque<Event>);

fn plain(event: &Event) -> Option<KeyCode> {
    match event {
        // A capital letter comes with Shift.
        Event::Key(key)
            if key.kind == KeyEventKind::Press
                && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
        {
            Some(key.code)
        }
        _ => None,
    }
}

impl Keys {
    /// Whether an event is here without reading one.
    pub(crate) fn waits(&self) -> bool {
        !self.0.is_empty()
    }

    /// The next event. `poll` and `read` are those of the terminal.
    pub(crate) fn next(
        &mut self,
        mut poll: impl FnMut(Duration) -> io::Result<bool>,
        mut read: impl FnMut() -> io::Result<Event>,
    ) -> io::Result<Event> {
        let first = match self.0.pop_front() {
            Some(event) => event,
            None => read()?,
        };
        if plain(&first) != Some(KeyCode::Esc) {
            return Ok(first);
        }
        for at in 0..2 {
            if self.0.len() == at {
                if !poll(Duration::ZERO)? {
                    return Ok(first);
                }
                self.0.push_back(read()?);
            }
            let code = plain(&self.0[at]);
            if at == 0 && !matches!(code, Some(KeyCode::Char('[' | 'O'))) {
                return Ok(first);
            }
        }
        let arrow = match plain(&self.0[1]) {
            Some(KeyCode::Char('A')) => KeyCode::Up,
            Some(KeyCode::Char('B')) => KeyCode::Down,
            Some(KeyCode::Char('C')) => KeyCode::Right,
            Some(KeyCode::Char('D')) => KeyCode::Left,
            _ => return Ok(first),
        };
        self.0.drain(..2);
        Ok(Event::Key(KeyEvent::new(arrow, KeyModifiers::ALT)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyCode::{Char, Esc, Left, Right, Up};
    use std::cell::RefCell;

    /// All events, if the terminal has them at once, or each alone with a pause behind it.
    fn taken(codes: &[KeyCode], at_once: bool) -> Vec<(KeyCode, KeyModifiers)> {
        let left: VecDeque<Event> = codes
            .iter()
            .map(|code| {
                let shift = matches!(code, Char('A'..='Z'));
                let with = [KeyModifiers::NONE, KeyModifiers::SHIFT][usize::from(shift)];
                Event::Key(KeyEvent::new(*code, with))
            })
            .collect();
        let left = RefCell::new(left);
        let (mut keys, mut out) = (Keys::default(), Vec::new());
        while keys.waits() || !left.borrow().is_empty() {
            let event = keys
                .next(
                    |_| Ok(at_once && !left.borrow().is_empty()),
                    || Ok(left.borrow_mut().pop_front().expect("no event")),
                )
                .unwrap();
            if let Event::Key(key) = event {
                out.push((key.code, key.modifiers - KeyModifiers::SHIFT));
            }
        }
        out
    }

    #[test]
    fn esc_and_an_arrow_at_once_are_option_and_the_arrow() {
        const ALT: KeyModifiers = KeyModifiers::ALT;
        const NONE: KeyModifiers = KeyModifiers::NONE;
        let held = [
            Esc,
            Char('['),
            Char('D'),
            Esc,
            Char('O'),
            Char('C'),
            Char('a'),
        ];
        assert_eq!(
            taken(&held, true),
            [(Left, ALT), (Right, ALT), (Char('a'), NONE)]
        );
        assert_eq!(taken(&[Esc, Char('['), Char('A')], true), [(Up, ALT)]);
        // By hand, or anything else, every key is its own, in its order.
        for (codes, at_once) in [
            (&[Esc, Char('['), Char('D')][..], false),
            (&[Esc][..], true),
            (&[Esc, Esc, Char('x')][..], true),
            (&[Esc, Char('[')][..], true),
            (&[Esc, Char('['), Char('x'), Char('D')][..], true),
            (&[Char('['), Char('D')][..], true),
        ] {
            let each: Vec<_> = codes.iter().map(|code| (*code, NONE)).collect();
            assert_eq!(taken(codes, at_once), each, "{codes:?}");
        }
    }
}
