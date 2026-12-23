//! Files named in the sentence of a new goal (DESIGN.md §25.1).
//!
//! What the screen lists is what goes out: the bodies are read, cleaned and masked when the file
//! is named, and read again before the goal starts.
use crate::interaction::paste;
use orch_contract::AttachmentIn;
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

/// The engine's limits for one goal (`phase0/session.rs`).
const MAX_BYTES: usize = 256 * 1024;
const MAX_FILES: usize = 8;
/// The socket takes one line of 256 KiB. This leaves room for the request around the texts.
const MAX_REQUEST: usize = 252 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Body {
    Ready {
        text: String,
        masked: bool,
    },
    /// Too large, or more than one request can carry.
    OverLimit,
    Unreadable,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Attached {
    path: PathBuf,
    pub name: String,
    pub body: Body,
}

impl Attached {
    pub fn input(&self) -> Option<AttachmentIn> {
        match &self.body {
            Body::Ready { text, .. } => Some(AttachmentIn {
                name: self.name.clone(),
                text: text.clone(),
            }),
            _ => None,
        }
    }
}

/// The bytes a text takes in the request.
fn wire_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |s| s.len())
}

pub(super) fn sentence_fits(text: &str) -> bool {
    wire_len(text) <= MAX_REQUEST
}

/// `요강.md를` names `요강.md`; `a.md5` and `a.md/b` name no text file.
fn file_word(word: &str) -> Option<&str> {
    let word = word.trim_start_matches(['"', '\'', '`', '(', '[', '<', '“', '‘']);
    let lower = word.to_ascii_lowercase();
    let mut ends = [".md", ".txt"]
        .into_iter()
        .flat_map(|ext| {
            lower
                .match_indices(ext)
                .map(move |(i, _)| (i, i + ext.len()))
        })
        .filter(|&(start, end)| {
            let next = word[end..].chars().next();
            start > 0
                && !next.is_some_and(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '\\')
                })
        });
    ends.next().map(|(_, end)| &word[..end])
}

/// Every regular file the sentence names, once each, in order.
pub(super) fn named(text: &str, dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for word in text.split_whitespace().filter_map(file_word) {
        let path = match (word.strip_prefix("~/"), std::env::var_os("HOME")) {
            (Some(rest), Some(home)) => Path::new(&home).join(rest),
            _ => dir.join(word),
        };
        // A pipe or a device would block the screen, so only regular files are opened.
        if !paths.contains(&path) && path.metadata().is_ok_and(|m| m.is_file()) {
            paths.push(path);
        }
    }
    paths
}

fn read(path: &Path) -> Body {
    let mut bytes = Vec::new();
    let limit = MAX_BYTES as u64 + 1;
    match File::open(path).and_then(|f| f.take(limit).read_to_end(&mut bytes)) {
        Ok(n) if n > MAX_BYTES => return Body::OverLimit,
        Ok(_) => {}
        Err(_) => return Body::Unreadable,
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Body::Unreadable;
    };
    let clean = paste::plain(&text);
    let safe = paste::masked(&clean);
    let masked = safe != clean;
    let text = safe.into_owned();
    if text.len() > MAX_BYTES {
        return Body::OverLimit;
    }
    Body::Ready { text, masked }
}

/// Read the files in order for as long as they fit beside the sentence.
pub(super) fn load(sentence: &str, paths: Vec<PathBuf>) -> Vec<Attached> {
    let mut room = MAX_REQUEST.saturating_sub(wire_len(sentence));
    let mut count = 0;
    let load = |path: PathBuf| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let name = paste::plain(&name).replace(['\n', '\t'], " ");
        let mut body = if count < MAX_FILES {
            read(&path)
        } else {
            Body::OverLimit
        };
        if let Body::Ready { text, .. } = &body {
            let size = wire_len(text) + wire_len(&name) + 32;
            if size <= room {
                room -= size;
                count += 1;
            } else {
                body = Body::OverLimit;
            }
        }
        Attached { path, name, body }
    };
    paths.into_iter().map(load).collect()
}

/// Whether the sentence still names the files that were read.
pub(super) fn same_files(files: &[Attached], paths: &[PathBuf]) -> bool {
    files.iter().map(|f| &f.path).eq(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_names_a_file_up_to_its_extension() {
        for (word, file) in [
            ("요강.md", Some("요강.md")),
            ("요강.md를", Some("요강.md")),
            ("(docs/Spec.TXT),", Some("docs/Spec.TXT")),
            ("`a.md`", Some("a.md")),
            ("a.md.", Some("a.md")),
            ("a.md5", None),
            ("a.md/b", None),
            (".md", None),
            ("요강", None),
        ] {
            assert_eq!(file_word(word), file, "{word}");
        }
    }
}
