//! The decision records of a repository (DESIGN.md §10): `docs/decisions/NNNN-<slug>.md`, a TOML
//! header between two `+++` lines and then the decision in plain text.
//!
//! One rule says which records an attempt has to keep to: those of `main` at its `base_sha`, in
//! force when it started ([`for_attempt`]). Its prompt and its checks both ask that, so a worker
//! is never checked against a rule it was not shown.

use std::collections::{BTreeSet, HashSet};

use serde::Deserialize;
use toml::value::Datetime;

use crate::cards::path_problem;
use crate::gitops::{Canonical, CanonicalError, EXEC_MODE, FILE_MODE, glob_text};
use crate::model::{CardKind, CardSpec};
use crate::protected::{glob_takes_in, globs_may_overlap, matches_any};

const DIR: &str = "docs/decisions/";
const MAX_BYTES: u64 = 32 * 1024;
const DAY_S: i64 = 86_400;

/// One record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Decision {
    /// The four digits its file name starts with.
    pub number: String,
    pub path: String,
    pub title: String,
    pub text: String,
    /// It applies to the cards that may change one of these.
    pub scope: Vec<String>,
    /// Those cards may not change these.
    pub forbid_paths: Vec<String>,
    /// The commander wrote it and no person confirmed it: it binds nobody.
    pub proposed: bool,
    supersedes: Vec<String>,
    /// The end of its last day, in UTC.
    expires: Option<f64>,
}

impl Decision {
    /// No record of a file, only the paths that records forbid, for [`forbidding`].
    pub(crate) fn forbids(forbid_paths: Vec<String>) -> Self {
        Self {
            forbid_paths,
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    scope: Vec<String>,
    #[serde(default)]
    origin: Origin,
    #[serde(default)]
    supersedes: Vec<String>,
    expires: Option<String>,
    #[serde(default)]
    forbid_paths: Vec<String>,
}

#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Origin {
    #[default]
    Person,
    Commander,
}

/// The records of one tree, by number.
#[derive(Debug, Default)]
pub struct Loaded {
    valid: Vec<Decision>,
    /// The path and the blob of each file that is named like a record and cannot be read as one.
    pub broken: Vec<(String, String)>,
}

fn is_number(text: &str) -> bool {
    text.len() == 4 && text.bytes().all(|b| b.is_ascii_digit())
}

/// The number of the record at `path`, if it is named like one.
fn number(path: &str) -> Option<&str> {
    let name = path.strip_prefix(DIR)?.strip_suffix(".md")?;
    let (number, slug) = name.split_once('-')?;
    (is_number(number) && !slug.is_empty() && !slug.contains('/')).then_some(number)
}

/// The end of the day `date` (`YYYY-MM-DD`) in UTC, in seconds since the Unix epoch.
fn end_of(date: &str) -> Option<f64> {
    let day = match date.parse().ok()? {
        Datetime {
            date: Some(day),
            time: None,
            offset: None,
        } => day,
        _ => return None,
    };
    // Days since the epoch, with the years counted from March so that a leap day ends one.
    let (month, day_of_month) = (i64::from(day.month), i64::from(day.day));
    let year = i64::from(day.year) - i64::from(month <= 2);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day_of_month - 1;
    let days = 365 * year + year / 4 - year / 100 + year / 400 + day_of_year - 719_468;
    Some(((days + 1) * DAY_S) as f64)
}

/// The record in the file at `path`, `None` when it is not written like one.
fn parse(path: &str, text: &str) -> Option<Decision> {
    let number = number(path)?;
    let text = text.replace("\r\n", "\n") + "\n";
    let (header, body) = text.strip_prefix("+++\n")?.split_once("\n+++\n")?;
    let header: Header = toml::from_str(header).ok()?;
    let globs = || header.scope.iter().chain(&header.forbid_paths);
    if header.scope.is_empty()
        || globs().any(|g| path_problem(g).is_some())
        || !(header.supersedes.iter()).all(|n| is_number(n) && n != number)
    {
        return None;
    }
    let expires = match &header.expires {
        Some(date) => Some(end_of(date)?),
        None => None,
    };
    let body = body.trim();
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    let (title, text) = match first.strip_prefix("# ") {
        Some(title) => (title, rest),
        None => (&path[DIR.len()..path.len() - ".md".len()], body),
    };
    let proposed = header.origin == Origin::Commander;
    Some(Decision {
        number: number.to_owned(),
        path: path.to_owned(),
        title: title.trim().to_owned(),
        text: text.trim().to_owned(),
        scope: header.scope,
        forbid_paths: if proposed {
            Vec::new()
        } else {
            header.forbid_paths
        },
        proposed,
        supersedes: header.supersedes,
        expires,
    })
}

/// The records in the tree of `rev`.
///
/// # Errors
/// Propagates Git failures. A file that is not written like a record is none: it is named in
/// [`Loaded::broken`].
pub fn load(git: &Canonical, rev: &str) -> Result<Loaded, CanonicalError> {
    let mut files = Vec::new();
    let mut out = Loaded::default();
    for (path, entry) in git.ls_tree(&git.tree_of(rev)?)? {
        let path = glob_text(&path).into_owned();
        if number(&path).is_none() {
            continue;
        }
        if matches!(entry.mode.as_str(), FILE_MODE | EXEC_MODE) {
            files.push((path, entry.oid));
        } else {
            out.broken.push((path, entry.oid));
        }
    }
    if files.is_empty() {
        return Ok(out);
    }
    let oids: Vec<&str> = files.iter().map(|(_, oid)| oid.as_str()).collect();
    git.blob_bytes(&oids, MAX_BYTES, |i, data| {
        let (path, oid) = &files[i];
        let text = data.and_then(|data| std::str::from_utf8(data).ok());
        match text.and_then(|text| parse(path, text)) {
            Some(decision) => out.valid.push(decision),
            None => out.broken.push((path.clone(), oid.clone())),
        }
        Ok(())
    })?;
    Ok(out)
}

impl Loaded {
    /// The records that hold at `at`. One stays replaced when the record that replaced it runs
    /// out, but a proposal replaces nothing.
    #[must_use]
    pub fn in_force(self, at: f64) -> Vec<Decision> {
        let replaced: HashSet<String> = self
            .valid
            .iter()
            .filter(|d| !d.proposed)
            .flat_map(|d| d.supersedes.iter().cloned())
            .collect();
        let mut valid = self.valid;
        valid.retain(|d| !replaced.contains(&d.number) && d.expires.is_none_or(|end| at < end));
        valid
    }
}

/// Those of `decisions` that a card has to keep to: the ones whose scope it may change. A plan
/// card is how a decision is replaced, so no path is forbidden to it (§9.3).
#[must_use]
pub fn applying(decisions: &[Decision], spec: &CardSpec) -> Vec<Decision> {
    let in_scope = |d: &&Decision| {
        d.scope.iter().any(|scope| {
            let mut owns = spec.owns_paths.iter();
            owns.any(|own| globs_may_overlap(scope, own, true))
        })
    };
    let mut out: Vec<Decision> = decisions.iter().filter(in_scope).cloned().collect();
    if spec.kind == CardKind::Plan {
        for d in &mut out {
            d.forbid_paths.clear();
        }
    }
    out
}

/// The decisions an attempt of a card has to keep to.
///
/// # Errors
/// Propagates Git failures.
pub fn for_attempt(
    git: &Canonical,
    base_sha: &str,
    started_at: f64,
    spec: &CardSpec,
) -> Result<Vec<Decision>, CanonicalError> {
    Ok(applying(&load(git, base_sha)?.in_force(started_at), spec))
}

/// The decision among `applying` ones that forbids a change of `path`.
#[must_use]
pub fn forbidding<'a>(applying: &'a [Decision], path: &str) -> Option<&'a Decision> {
    let mut all = applying.iter();
    all.find(|d| matches_any(path, &d.forbid_paths, true))
}

/// The numbers of the decisions that together forbid everything a card may change.
#[must_use]
pub fn leaving_nothing(applying: &[Decision], spec: &CardSpec) -> Option<String> {
    let mut numbers = BTreeSet::new();
    for own in &spec.owns_paths {
        let covers = |d: &&Decision| d.forbid_paths.iter().any(|g| glob_takes_in(g, own, true));
        numbers.insert(applying.iter().find(covers)?.number.as_str());
    }
    (!numbers.is_empty()).then(|| numbers.into_iter().collect::<Vec<_>>().join(", "))
}

/// The record with this header in the file `name`.
#[cfg(test)]
pub(crate) fn record(name: &str, header: &str) -> Option<Decision> {
    let text = format!("+++\n{header}\n+++\n# Use SQLite only\nOne file is enough.\n");
    parse(&format!("{DIR}{name}"), &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(records: &[(&str, &str)]) -> Loaded {
        Loaded {
            valid: records.iter().map(|(p, h)| record(p, h).unwrap()).collect(),
            broken: Vec::new(),
        }
    }

    fn numbers(decisions: &[Decision]) -> Vec<&str> {
        decisions.iter().map(|d| d.number.as_str()).collect()
    }

    fn card(kind: CardKind, owns: &[&str]) -> CardSpec {
        let mut spec = CardSpec::new("card", kind, "Card", "Do it");
        spec.owns_paths = owns.iter().map(|p| (*p).to_owned()).collect();
        spec
    }

    #[test]
    fn a_record_has_a_header_and_a_text() {
        let found = record(
            "0001-use-sqlite.md",
            "scope = [\"src/store/**\"]\nforbid_paths = [\"src/old/\"]\nsupersedes = [\"0000\"]",
        )
        .unwrap();
        assert_eq!(found.number, "0001");
        assert_eq!(found.title, "Use SQLite only");
        assert_eq!(found.text, "One file is enough.");
        assert_eq!(found.scope, ["src/store/**"]);
        assert_eq!(found.forbid_paths, ["src/old/"]);
        assert!(!found.proposed);

        let untitled = "+++\r\nscope = [\"**\"]\r\n+++\r\nKeep it small.";
        let untitled = parse("docs/decisions/0002-small.md", untitled).unwrap();
        assert_eq!(untitled.title, "0002-small");
        assert_eq!(untitled.text, "Keep it small.");
    }

    #[test]
    fn what_a_record_does_not_say_right_is_not_guessed() {
        for header in [
            "",
            "scope = []",
            "scope = [\"/etc\"]",
            "scope = [\"**\"]\nforbid_path = [\"a\"]",
            "scope = [\"**\"]\nforbid_paths = [\"../a\"]",
            "scope = [\"**\"]\nsupersedes = [\"1\"]",
            "scope = [\"**\"]\nsupersedes = [\"0001\"]",
            "scope = [\"**\"]\norigin = \"worker\"",
            "scope = [\"**\"]\nexpires = \"2027-02-30\"",
            "scope = [\"**\"]\nexpires = \"soon\"",
        ] {
            assert_eq!(record("0001-a.md", header), None, "{header}");
        }
        assert_eq!(parse("docs/decisions/0001-a.md", "# No header\n"), None);
        for path in [
            "README.md",
            "1-a.md",
            "0001.md",
            "0001-a.txt",
            "0001-a/b.md",
        ] {
            assert_eq!(number(&format!("docs/decisions/{path}")), None, "{path}");
        }
    }

    #[test]
    fn a_record_holds_to_the_end_of_its_last_day() {
        assert_eq!(end_of("1970-01-01"), Some(86_400.0));
        assert_eq!(end_of("2000-02-29"), Some(951_868_800.0));
        assert_eq!(end_of("2027-06-30"), Some(1_814_400_000.0));
        let at = |now| {
            let records = loaded(&[("0001-a.md", "scope = [\"**\"]\nexpires = \"2027-06-30\"")]);
            records.in_force(now).len()
        };
        assert_eq!((at(1_814_399_999.0), at(1_814_400_000.0)), (1, 0));
    }

    #[test]
    fn a_replaced_record_does_not_hold_but_a_proposal_replaces_nothing() {
        let records = loaded(&[
            ("0001-a.md", "scope = [\"**\"]"),
            ("0002-b.md", "scope = [\"**\"]"),
            (
                "0003-c.md",
                "scope = [\"**\"]\nsupersedes = [\"0001\"]\nexpires = \"2020-01-01\"",
            ),
            (
                "0004-d.md",
                "scope = [\"**\"]\nsupersedes = [\"0002\"]\norigin = \"commander\"\nforbid_paths = [\"a\"]",
            ),
        ]);
        let found = records.in_force(1_800_000_000.0);
        assert_eq!(numbers(&found), ["0002", "0004"]);
        assert!(found[1].proposed);
        assert_eq!(forbidding(&found, "a"), None);
    }

    #[test]
    fn a_decision_applies_to_the_cards_that_may_change_its_scope() {
        let found = loaded(&[(
            "0001-a.md",
            "scope = [\"src/store/**\"]\nforbid_paths = [\"src/store/old/**\"]",
        )])
        .in_force(0.0);
        let to = |kind, owns: &[&str]| applying(&found, &card(kind, owns));
        assert_eq!(
            numbers(&to(CardKind::Build, &["src/store/db.py"])),
            ["0001"]
        );
        assert_eq!(numbers(&to(CardKind::Build, &["src/ui/**"])), [""; 0]);

        let build = to(CardKind::Build, &["src/**"]);
        assert_eq!(
            forbidding(&build, "src/Store/old/a.py").map(|d| d.number.as_str()),
            Some("0001")
        );
        assert_eq!(forbidding(&build, "src/store/db.py"), None);
        let plan = to(CardKind::Plan, &["src/**"]);
        assert_eq!(numbers(&plan), ["0001"]);
        assert_eq!(forbidding(&plan, "src/store/old/a.py"), None);
    }

    #[test]
    fn a_card_with_a_path_left_can_still_pass() {
        let found = loaded(&[
            ("0001-a.md", "scope = [\"**\"]\nforbid_paths = [\"a/**\"]"),
            ("0002-b.md", "scope = [\"**\"]\nforbid_paths = [\"b/**\"]"),
        ])
        .in_force(0.0);
        let left = |owns: &[&str]| leaving_nothing(&found, &card(CardKind::Chore, owns));
        assert_eq!(left(&["b/x.py", "a/x/"]).as_deref(), Some("0001, 0002"));
        assert_eq!(left(&["a/x.py", "c.py"]), None);
        assert_eq!(left(&["**"]), None);
        assert_eq!(left(&[]), None);
    }

    #[test]
    fn a_wildcard_within_a_forbidden_one_leaves_nothing() {
        let left = |forbidden: &str, own: &str| {
            let header = format!("scope = [\"**\"]\nforbid_paths = [\"{forbidden}\"]");
            let found = loaded(&[("0001-a.md", &header)]).in_force(0.0);
            leaving_nothing(&found, &card(CardKind::Chore, &[own])).is_none()
        };
        for (forbidden, own) in [
            ("src/*.py", "src/old*.py"),
            ("src/*.py", "src/Old?.PY"),
            ("src/*old*", "src/*old*.py"),
            ("**/test_*.py", "tests/**/test_store_*.py"),
            ("src/a?.py", "src/a?.py"),
        ] {
            assert!(!left(forbidden, own), "{forbidden} {own}");
        }
        for (forbidden, own) in [
            ("src/old*.py", "src/*.py"),
            ("src/*.py", "src/old*"),
            ("src/a?.py", "src/a*.py"),
            ("src/a?*.py", "src/a*.py"),
            ("src/*.py", "src/**"),
            ("src/*.py", "src/*/old*.py"),
        ] {
            assert!(left(forbidden, own), "{forbidden} {own}");
        }
    }
}
