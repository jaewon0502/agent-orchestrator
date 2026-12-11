//! Manager-issued ids (DESIGN.md §3.1, §18.1, §32.1). The manager issues every id; the
//! contract only carries them, and `TargetRef` refuses a string that is not one.
//! Reference: `ids.py` (`Kind`, `parse_id`).

use serde::{Deserialize, Serialize};
use std::fmt;

/// What an id names: its one-letter prefix. v5 adds D, F, B, K and N (§32.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum Kind {
    #[serde(rename = "R")]
    Repo,
    #[serde(rename = "G")]
    Goal,
    #[serde(rename = "C")]
    Card,
    #[serde(rename = "L")]
    Lineage,
    #[serde(rename = "A")]
    Attempt,
    #[serde(rename = "V")]
    Verdict,
    #[serde(rename = "M")]
    Merge,
    #[serde(rename = "E")]
    Event,
    /// A package request (`package_requests`).
    #[serde(rename = "D")]
    PackageRequest,
    /// Feedback on a goal (`feedbacks`).
    #[serde(rename = "F")]
    Feedback,
    /// A briefing (`briefings`).
    #[serde(rename = "B")]
    Briefing,
    /// A personal skill (`personal_skills`, U42).
    #[serde(rename = "K")]
    Skill,
    /// A lesson candidate (`lessons`, U50).
    #[serde(rename = "N")]
    Lesson,
}

impl Kind {
    pub const ALL: [Kind; 13] = [
        Kind::Repo,
        Kind::Goal,
        Kind::Card,
        Kind::Lineage,
        Kind::Attempt,
        Kind::Verdict,
        Kind::Merge,
        Kind::Event,
        Kind::PackageRequest,
        Kind::Feedback,
        Kind::Briefing,
        Kind::Skill,
        Kind::Lesson,
    ];

    pub const fn letter(self) -> char {
        match self {
            Kind::Repo => 'R',
            Kind::Goal => 'G',
            Kind::Card => 'C',
            Kind::Lineage => 'L',
            Kind::Attempt => 'A',
            Kind::Verdict => 'V',
            Kind::Merge => 'M',
            Kind::Event => 'E',
            Kind::PackageRequest => 'D',
            Kind::Feedback => 'F',
            Kind::Briefing => 'B',
            Kind::Skill => 'K',
            Kind::Lesson => 'N',
        }
    }

    /// Zero padding of the number: cards are "C00123" (§3.1), the rest are unpadded.
    const fn width(self) -> usize {
        match self {
            Kind::Card => 5,
            _ => 0,
        }
    }
}

/// A string that is not a whole manager id (of the expected kind).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotAnId {
    pub text: String,
    pub kind: Option<Kind>,
}

impl fmt::Display for NotAnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Some(k) => write!(f, "not a {k:?} id: {:?}", self.text),
            None => write!(f, "not a manager id: {:?}", self.text),
        }
    }
}

impl std::error::Error for NotAnId {}

/// `C00007` for `(Kind::Card, 7)`. Ids start at 1.
pub fn format_id(kind: Kind, n: u64) -> Option<String> {
    (n >= 1).then(|| format!("{}{n:0width$}", kind.letter(), width = kind.width()))
}

/// Parses one whole id: the kind's letter, then ASCII digits worth at least 1 (cards at least
/// five digits). With `kind`, only that kind is accepted.
pub fn parse_id(text: &str, kind: Option<Kind>) -> Result<(Kind, u64), NotAnId> {
    let err = || NotAnId {
        text: text.to_owned(),
        kind,
    };
    let mut chars = text.chars();
    let letter = chars.next().ok_or_else(err)?;
    let found = Kind::ALL
        .into_iter()
        .find(|k| k.letter() == letter)
        .ok_or_else(err)?;
    if kind.is_some_and(|k| k != found) {
        return Err(err());
    }
    let digits = chars.as_str();
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || digits.len() < found.width()
    {
        return Err(err());
    }
    match digits.parse::<u64>() {
        Ok(n) if n >= 1 => Ok((found, n)),
        _ => Err(err()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_refuse_what_ids_py_refuses() {
        for k in Kind::ALL {
            let id = format_id(k, 42).unwrap();
            assert_eq!(parse_id(&id, Some(k)), Ok((k, 42)));
            assert_eq!(parse_id(&id, None), Ok((k, 42)));
        }
        assert_eq!(format_id(Kind::Card, 7).as_deref(), Some("C00007"));
        assert_eq!(format_id(Kind::Goal, 0), None);
        for bad in [
            "", "C", "C0042", "C00000", "G0", "X12", "G12a", "g12", "G-1", "G+1", "G١٢",
        ] {
            assert!(parse_id(bad, None).is_err(), "{bad:?} parsed");
        }
        assert!(parse_id("G12", Some(Kind::Card)).is_err());
        assert_eq!(
            parse_id("C123456", Some(Kind::Card)),
            Ok((Kind::Card, 123_456))
        );
    }
}
