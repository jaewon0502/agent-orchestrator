//! The engine's own domain types (`src/orch/model.py`): a card as submitted and the classes
//! it asks for. The shared enums (`CardKind`, `CardState`, ...) live in `orch_contract`.

pub use orch_contract::shared::CardKind;

pub use crate::criteria::{DoneCriterion, Expect};
pub use crate::sizing::Size;

/// The card kind's name in a card file.
#[must_use]
pub fn kind_str(kind: CardKind) -> &'static str {
    match kind {
        CardKind::Build => "build",
        CardKind::Test => "test",
        CardKind::Plan => "plan",
        _ => "chore",
    }
}

/// A card kind from its name in a card file.
#[must_use]
pub fn parse_kind(text: &str) -> Option<CardKind> {
    [
        CardKind::Build,
        CardKind::Test,
        CardKind::Plan,
        CardKind::Chore,
    ]
    .into_iter()
    .find(|k| kind_str(*k) == text)
}

/// Side-effect class (§6.1). P1a runs SE0-SE2 and refuses SE4 at intake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effect {
    Se0,
    Se1,
    Se2,
    Se3,
    Se4,
}

impl Effect {
    pub const ALL: [Self; 5] = [Self::Se0, Self::Se1, Self::Se2, Self::Se3, Self::Se4];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Se0 => "SE0",
            Self::Se1 => "SE1",
            Self::Se2 => "SE2",
            Self::Se3 => "SE3",
            Self::Se4 => "SE4",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == text)
    }

    /// The number after "SE".
    #[must_use]
    pub fn rank(self) -> u8 {
        match self {
            Self::Se0 => 0,
            Self::Se1 => 1,
            Self::Se2 => 2,
            Self::Se3 => 3,
            Self::Se4 => 4,
        }
    }
}

/// Runner class (§7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Runner {
    R0,
    R1,
    R2,
    R3,
}

impl Runner {
    pub const ALL: [Self; 4] = [Self::R0, Self::R1, Self::R2, Self::R3];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::R0 => "R0",
            Self::R1 => "R1",
            Self::R2 => "R2",
            Self::R3 => "R3",
        }
    }
}

/// A build card's acceptance tests, or a test card's own (§3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acceptance {
    /// Slug in the submitted file, card id once stored.
    pub card: String,
    /// Globs, repository-relative.
    pub paths: Vec<String>,
    pub test_ids: Vec<String>,
}

/// A card as submitted (§3.1). Field names follow the card JSON.
#[derive(Clone, Debug, PartialEq)]
pub struct CardSpec {
    pub slug: String,
    pub kind: CardKind,
    pub title: String,
    pub instructions: String,
    /// Slugs as submitted, ids once stored.
    pub depends_on: Vec<String>,
    pub owns_paths: Vec<String>,
    /// Required for build cards (§3.2 item 3).
    pub acceptance: Option<Acceptance>,
    pub done_criteria: Vec<DoneCriterion>,
    pub size_planned: Size,
    pub effect_request: Effect,
    pub untrusted_inputs: bool,
    pub timeout_min: i64,
    pub context_files: Vec<String>,
    pub milestone: Option<String>,
    pub artifact_out_est_gb: Option<f64>,
    pub input_refs: Vec<String>,
    /// The goal-wide acceptance card (§3.2 item 4); its kind must be test.
    pub end_to_end: bool,
}

impl CardSpec {
    /// A card with the reference's defaults for every optional field.
    #[must_use]
    pub fn new(slug: &str, kind: CardKind, title: &str, instructions: &str) -> Self {
        Self {
            slug: slug.to_owned(),
            kind,
            title: title.to_owned(),
            instructions: instructions.to_owned(),
            depends_on: Vec::new(),
            owns_paths: Vec::new(),
            acceptance: None,
            done_criteria: Vec::new(),
            size_planned: Size::Small,
            effect_request: Effect::Se1,
            untrusted_inputs: false,
            timeout_min: 45,
            context_files: Vec::new(),
            milestone: None,
            artifact_out_est_gb: None,
            input_refs: Vec::new(),
            end_to_end: false,
        }
    }
}
