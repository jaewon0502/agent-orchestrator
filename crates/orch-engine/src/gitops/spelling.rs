//! What collected files are called on a disk that takes two spellings of a name for one, as the
//! disk of a Mac does with letter case and with the composed and decomposed form of a letter.
//!
//! git answers there with the spelling it already has. A file a worker renamed in letter case
//! alone would be stored under its old name, and a tracked file with a decomposed name (Hangul
//! written by a Mac program) would be listed as a new, composed one and stored twice. So the
//! names are compared with the ones in the folders themselves. On a disk where each spelling is
//! a file of its own nothing changes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use unicode_normalization::UnicodeNormalization as _;

use super::canonical::TreeEntry;
use super::worktree::{open_dir, sys};
use crate::casefold::casefold;

/// The folders of a work tree. A test has one on a disk of its own kind.
trait Folders {
    /// The names in `dir` (empty: the work tree itself).
    fn list(&self, dir: &[u8]) -> HashSet<OsString>;
    /// Whether the disk finds something under `path`, spelled like that or not.
    fn opens(&self, path: &[u8]) -> bool;
}

/// The work tree this is open on.
impl Folders for RawFd {
    fn list(&self, dir: &[u8]) -> HashSet<OsString> {
        open_dir(*self, dir)
            .and_then(|fd| sys::list_dir(&fd).ok())
            .map(HashSet::from_iter)
            .unwrap_or_default()
    }

    fn opens(&self, path: &[u8]) -> bool {
        let (dir, name) = split_leaf(path);
        open_dir(*self, dir).is_some_and(|fd| sys::lstat_at(fd.as_raw_fd(), name).is_ok())
    }
}

/// The names in a work tree, each folder listed once.
struct Disk<F> {
    folders: F,
    listed: HashMap<Vec<u8>, HashSet<OsString>>,
}

/// The paths to collect from the work tree `root` is open on; see [`Disk::respell`].
pub(super) fn respell(
    root: RawFd,
    tracked: BTreeSet<OsString>,
    hidden: &BTreeMap<OsString, TreeEntry>,
    others: BTreeSet<OsString>,
) -> BTreeSet<OsString> {
    Disk::new(root).respell(tracked, hidden, others)
}

impl<F: Folders> Disk<F> {
    fn new(folders: F) -> Self {
        Self {
            folders,
            listed: HashMap::new(),
        }
    }

    /// The paths to collect: `tracked` (the start tree with the hidden files) and the `others`
    /// git listed, under the names the disk has for them now.
    fn respell(
        &mut self,
        tracked: BTreeSet<OsString>,
        hidden: &BTreeMap<OsString, TreeEntry>,
        others: BTreeSet<OsString>,
    ) -> BTreeSet<OsString> {
        let mut paths: BTreeSet<OsString> = tracked
            .iter()
            .map(|path| {
                if hidden.contains_key(path) {
                    path.clone()
                } else {
                    self.renamed(&tracked, path)
                }
            })
            .collect();
        let mut forms = BTreeMap::new();
        if others.iter().any(|p| !p.as_bytes().is_ascii()) {
            for path in tracked.iter().filter(|p| !p.as_bytes().is_ascii()) {
                for form in upwards(path.as_bytes()) {
                    let composed = composed(form);
                    if composed != form {
                        forms.insert(composed, form.to_vec());
                    }
                }
            }
        }
        paths.extend(others.into_iter().map(|path| {
            let bytes = path.as_bytes();
            for part in upwards(bytes) {
                if let Some(form) = forms.get(part)
                    && let Some(there) = self.actual(part)
                    && self.actual(form) == Some(there)
                {
                    return OsString::from_vec([form, &bytes[part.len()..]].concat());
                }
            }
            path
        }));
        paths
    }

    /// The tracked `path`, with each part that the disk has in another letter case spelled as it
    /// is there. A spelling the tree has too stays: `Docs/a` and `docs/b` share one folder on
    /// such a disk, and neither was renamed.
    fn renamed(&mut self, tracked: &BTreeSet<OsString>, path: &OsStr) -> OsString {
        let Some(there) = self.actual(path.as_bytes()) else {
            return path.to_owned();
        };
        if there == path.as_bytes() {
            return path.to_owned();
        }
        let mut name = Vec::new();
        for (was, is) in path
            .as_bytes()
            .split(|b| *b == b'/')
            .zip(there.split(|b| *b == b'/'))
        {
            let new = join(&name, is);
            name = if composed(was) == composed(is) || holds(tracked, &new) {
                join(&name, was)
            } else {
                new
            };
        }
        OsString::from_vec(name)
    }

    /// `path` as the folders on its way spell it; `None` when nothing is there.
    fn actual(&mut self, path: &[u8]) -> Option<Vec<u8>> {
        let mut at = Vec::new();
        for part in path.split(|b| *b == b'/') {
            let asked = join(&at, part);
            let folders = &self.folders;
            let names = self
                .listed
                .entry(at)
                .or_insert_with_key(|dir| folders.list(dir));
            if names.contains(OsStr::from_bytes(part)) {
                at = asked;
                continue;
            }
            let name = names
                .iter()
                .find(|n| folded(n.as_bytes()) == folded(part))
                .filter(|_| self.folders.opens(&asked))?;
            at = join(split_leaf(&asked).0, name.as_bytes());
        }
        Some(at)
    }
}

/// `path` is one of `paths` or a folder of one.
fn holds(paths: &BTreeSet<OsString>, path: &[u8]) -> bool {
    let inside = OsString::from_vec(join(path, b""));
    paths.contains(OsStr::from_bytes(path))
        || paths
            .range(inside.clone()..)
            .next()
            .is_some_and(|p| p.as_bytes().starts_with(inside.as_bytes()))
}

/// `path`, then each folder it is in, from the inside out.
fn upwards(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::successors(Some(path), |p| {
        p.iter().rposition(|b| *b == b'/').map(|i| &p[..i])
    })
}

fn split_leaf(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|b| *b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_vec()
    } else {
        [dir, b"/", name].concat()
    }
}

/// `name` in the composed form (NFC); a name that is not UTF-8 as it is.
fn composed(name: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(name) {
        Ok(text) => text.nfc().collect::<String>().into_bytes(),
        Err(_) => name.to_vec(),
    }
}

/// `name` without letter case and Unicode form.
fn folded(name: &[u8]) -> Vec<u8> {
    match String::from_utf8(composed(name)) {
        Ok(text) => casefold(&text).into_bytes(),
        Err(_) => name.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPOSED: &str = "\u{d55c}";
    const DECOMPOSED: &str = "\u{1112}\u{1161}\u{11ab}";

    fn set(paths: &[&str]) -> BTreeSet<OsString> {
        paths.iter().map(OsString::from).collect()
    }

    /// A work tree with `files`; `mac`: its disk takes the spellings of a name for one.
    struct Fake<'a> {
        mac: bool,
        files: &'a [&'a str],
    }

    impl Fake<'_> {
        fn key(&self, path: &[u8]) -> Vec<u8> {
            if self.mac {
                folded(path)
            } else {
                path.to_vec()
            }
        }

        fn below(&self, dir: &[u8], file: &str) -> bool {
            dir.is_empty()
                || self
                    .key(file.as_bytes())
                    .starts_with(&self.key(&join(dir, b"")))
        }
    }

    impl Folders for Fake<'_> {
        fn list(&self, dir: &[u8]) -> HashSet<OsString> {
            let level = dir.split(|b| *b == b'/').filter(|p| !p.is_empty()).count();
            self.files
                .iter()
                .filter(|f| self.below(dir, f))
                .filter_map(|f| f.split('/').nth(level))
                .map(OsString::from)
                .collect()
        }

        fn opens(&self, path: &[u8]) -> bool {
            self.files
                .iter()
                .any(|f| self.key(f.as_bytes()) == self.key(path) || self.below(path, f))
        }
    }

    fn collected(mac: bool, files: &[&str], tracked: &[&str], others: &[&str]) -> Vec<String> {
        Disk::new(Fake { mac, files })
            .respell(set(tracked), &BTreeMap::new(), set(others))
            .into_iter()
            .map(|p| p.into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_rename_in_letter_case_alone_is_collected_under_the_new_name() {
        for mac in [true, false] {
            // Elsewhere git lists the new names itself, and the old ones are not there.
            let others: &[&str] = if mac { &[] } else { &["Sub/B.py", "User.py"] };
            let got = collected(
                mac,
                &["User.py", "Sub/B.py", "same.py"],
                &["user.py", "sub/b.py", "same.py", "gone.py"],
                others,
            );
            let mut want = vec!["Sub/B.py", "User.py", "gone.py", "same.py"];
            if !mac {
                want.extend(["sub/b.py", "user.py"]);
            }
            assert_eq!(got, want, "mac: {mac}");
        }
    }

    #[test]
    fn folders_the_tree_already_spells_in_two_ways_are_no_rename() {
        let files = ["Docs/a.md", "Docs/b.md", "Docs/new.md"];
        assert_eq!(
            collected(true, &files, &["Docs/a.md", "docs/b.md"], &["Docs/new.md"]),
            ["Docs/a.md", "Docs/new.md", "docs/b.md"]
        );
    }

    #[test]
    fn a_decomposed_name_is_collected_once_and_keeps_its_spelling() {
        let (dir, file) = (format!("{DECOMPOSED}/a.md"), format!("{DECOMPOSED}.md"));
        let tracked = [dir.as_str(), file.as_str()];
        // As git on a Mac lists them: composed.
        let [new, inside, again] = ["/new.md", "/a.md", ".md"].map(|s| format!("{COMPOSED}{s}"));
        let others = [new.as_str(), &inside, &again];
        let fresh = format!("{DECOMPOSED}/new.md");
        // The second one is written again under its composed name.
        for on_disk in [&file, &again] {
            let files = [dir.as_str(), on_disk, &fresh];
            assert_eq!(
                collected(true, &files, &tracked, &others),
                [file.as_str(), &dir, &fresh]
            );
        }
        // Where the two spellings are two files, both are collected.
        let files = [dir.as_str(), &file, &new, &again];
        let got = collected(false, &files, &tracked, &[&new, &again]);
        assert_eq!(got, [file.as_str(), &dir, &again, &new]);
    }
}
