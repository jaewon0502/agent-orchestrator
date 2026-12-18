//! The five playbooks as data (DESIGN.md §27.7 'milestone templates by playbook', §25.4,
//! §28.3 `playbooks`, U53): the milestone roles a playbook gives the blueprint and Planner
//! Lite, the running proof it collects by default, and which way a test a `kind=test` or
//! `kind=chore` card adds or changes must go on the base tree (red-on-base, U55, §30 X34).
//!
//! Only data. Choosing a playbook from screen 0's input (§25.1 signals), writing each
//! milestone's `goal`, running the proofs and the hillclimb stop rule live elsewhere; they read
//! this table, so the roles and defaults are written once.

use orch_contract::{BasePolarity, Milestone, MilestoneRole, PlaybookKind, ProofKind};

/// Where a goal's running product is driven from. The §27.7 table names the default proof by
/// it: 'web', 'API' and 'CLI'. A goal may have more than one (a web app with an HTTP API).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Surface {
    Web,
    Api,
    Cli,
}

impl Surface {
    pub const ALL: [Surface; 3] = [Surface::Web, Surface::Api, Surface::Cli];

    /// The proof kinds that drive this surface by default.
    #[must_use]
    pub const fn proofs(self) -> &'static [ProofKind] {
        match self {
            Surface::Web => &[
                ProofKind::Screenshot,
                ProofKind::DomCheck,
                ProofKind::StateChart,
            ],
            Surface::Api => &[ProofKind::HttpCheck],
            Surface::Cli => &[ProofKind::CliTranscript],
        }
    }
}

/// What a playbook collects as running proof by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultProofs {
    /// The proofs of each surface the goal has ([`Surface::proofs`]). For `bugfix` these
    /// drive the path the symptom was seen on.
    BySurface,
    /// These kinds, whatever the surface (`hillclimb`: the measured metric and the submission
    /// limits).
    Fixed(&'static [ProofKind]),
    /// None of its own: the regression sweep over the Feature Map, which every `accept_sweep`
    /// milestone runs, is its proof (`gardening`).
    SweepOnly,
}

impl DefaultProofs {
    /// The proof kinds for a goal driven from `surfaces`, in the order the table gives them.
    #[must_use]
    pub fn kinds(self, surfaces: &[Surface]) -> Vec<ProofKind> {
        match self {
            DefaultProofs::BySurface => Surface::ALL
                .iter()
                .filter(|s| surfaces.contains(s))
                .flat_map(|s| s.proofs().iter().copied())
                .collect(),
            DefaultProofs::Fixed(kinds) => kinds.to_vec(),
            DefaultProofs::SweepOnly => Vec::new(),
        }
    }
}

/// One row of the §27.7 table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Template {
    pub kind: PlaybookKind,
    /// The roles of M1, M2 and M3, in that order.
    pub roles: [MilestoneRole; 3],
    pub proofs: DefaultProofs,
    /// Whether the blueprint may put one key choice to an arena (only `prototype`, §27.7
    /// arena).
    pub arena: bool,
}

impl Template {
    /// The role of `milestone`, or `None` for a milestone this build does not know
    /// (`Milestone` is `non_exhaustive`).
    #[must_use]
    pub fn role(&self, milestone: Milestone) -> Option<MilestoneRole> {
        Milestone::ALL
            .iter()
            .position(|m| *m == milestone)
            .map(|i| self.roles[i])
    }
}

/// The §27.7 table, one row per playbook in [`PlaybookKind::ALL`] order.
pub const TEMPLATES: [Template; 5] = [
    Template {
        kind: PlaybookKind::Feature,
        roles: [
            MilestoneRole::Demo,
            MilestoneRole::Extend,
            MilestoneRole::AcceptSweep,
        ],
        proofs: DefaultProofs::BySurface,
        arena: false,
    },
    Template {
        kind: PlaybookKind::Prototype,
        roles: [
            MilestoneRole::Demo,
            MilestoneRole::Extend,
            MilestoneRole::AcceptSweep,
        ],
        proofs: DefaultProofs::BySurface,
        arena: true,
    },
    Template {
        kind: PlaybookKind::Bugfix,
        roles: [
            MilestoneRole::Repro,
            MilestoneRole::RootFix,
            MilestoneRole::AcceptSweep,
        ],
        proofs: DefaultProofs::BySurface,
        arena: false,
    },
    Template {
        kind: PlaybookKind::Hillclimb,
        roles: [
            MilestoneRole::Baseline,
            MilestoneRole::Experiment,
            MilestoneRole::Confirm,
        ],
        proofs: DefaultProofs::Fixed(&[ProofKind::Metric, ProofKind::LimitCheck]),
        arena: false,
    },
    Template {
        kind: PlaybookKind::Gardening,
        roles: [
            MilestoneRole::Lock,
            MilestoneRole::Cleanup,
            MilestoneRole::AcceptSweep,
        ],
        proofs: DefaultProofs::SweepOnly,
        arena: false,
    },
];

/// The row for `kind`, or `None` for a playbook this build does not know (`PlaybookKind` is
/// `non_exhaustive`).
#[must_use]
pub fn template(kind: PlaybookKind) -> Option<&'static Template> {
    TEMPLATES.iter().find(|t| t.kind == kind)
}

/// Which way a test a `kind=test` or `kind=chore` card of a milestone with `role` adds or
/// changes must go on the base tree. A test must fail there (a test that passes without the
/// implementation is fake), except `gardening`'s `lock` tests, which pin the behaviour of
/// today's code and so must pass on it.
#[must_use]
pub const fn polarity(role: MilestoneRole) -> BasePolarity {
    match role {
        MilestoneRole::Lock => BasePolarity::MustPass,
        _ => BasePolarity::MustFail,
    }
}

/// `HillclimbStop.min_experiments` the parser fills in when the input does not say (§27.7
/// hillclimb: 'template default 5'): a lucky first result does not end M2.
pub const MIN_EXPERIMENTS: i64 = 5;
