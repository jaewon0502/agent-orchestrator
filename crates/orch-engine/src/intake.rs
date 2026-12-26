//! Card intake (`src/orch/cards.py`, second half): a parsed card file against itself, its goal,
//! the stored cards of the repo and main's files (DESIGN §3.2 items 1-5), then lineage
//! attachment and id issue (§3.1, §5). All or nothing: any refusal and no id is issued.
//!
//! The checks after the run (`checks`) stay the authority on paths. Intake refuses what it
//! can already tell could never pass, and adds notes the person reads with the accepted cards.
//!
//! Planned differences: a lineage id whose number does not fit in 62 bits orders after every
//! other stored lineage (the reference reads any length); the manager issues lineage ids, so
//! no stored one is that long.

use std::collections::{HashMap, HashSet};

use orch_contract::ids::{Kind, parse_id};
use regex::Regex;
use std::sync::LazyLock;

use crate::cards::{Code, IntakeError, MAX_CARDS, Why, duplicate_slugs, norm_glob, validate_spec};
use crate::criteria::strip_params;
use crate::decisions::{self, Decision};
use crate::model::{
    Acceptance, Card, CardKind, CardSpec, CardState, Effect, Goal, GoalState, Size,
};
use crate::protected::{
    self as prot, CONTROL, CONTROL_GLOBS, glob_covers, glob_match, globs_may_overlap, is_literal,
    matches_any,
};
use crate::testfiles::is_test_file;

const NO_ROOTS: &[&str] = &[];
const NO_NAMES: Option<&[&str]> = None;

/// An existing lineage as the manager stores it (§3.1, §5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineageInfo {
    /// `L1`.
    pub id: String,
    pub owns_paths: Vec<String>,
    pub test_ids: Vec<String>,
    /// Three strikes or a blocked attempt; `orch unhold` clears it.
    pub held: bool,
}

/// A note intake adds to an accepted card. The event log holds it as JSON.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Note {
    /// A build card's instructions name a test file main has.
    InstructionTestFile(String),
    /// The instructions name a file main has outside the card's paths.
    InstructionOutside(String),
    /// A small plan card that may change protected files is sized standard.
    SizeRaised,
    /// The card overlapped several lineages and joined the oldest: (joined, the others).
    JoinedOldest(String, Vec<String>),
    /// The card overlaps held lineages and waits for `orch unhold`.
    HeldLineages(Vec<String>),
}

/// One card intake accepted.
#[derive(Clone, Debug, PartialEq)]
pub struct AcceptedCard {
    pub card: Card,
    pub new_lineage: bool,
    /// The card overlaps a held lineage: it must not start until `orch unhold` (§3.1).
    pub blocked_by_hold: bool,
    pub held_lineages: Vec<String>,
    /// Other lineages the card overlapped but did not join (it joined the oldest).
    pub also_overlapped: Vec<String>,
    pub notes: Vec<Note>,
}

/// Intake's answer: refusals, or the accepted cards and the lineages they start.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct IntakeResult {
    pub errors: Vec<IntakeError>,
    pub cards: Vec<AcceptedCard>,
    pub new_lineages: Vec<LineageInfo>,
}

impl IntakeResult {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }

    fn refused(errors: Vec<IntakeError>) -> Self {
        Self {
            errors,
            ..Self::default()
        }
    }
}

fn err(errors: &mut Vec<IntakeError>, code: Code, slug: Option<&str>, why: Why) {
    errors.push(IntakeError {
        code,
        slug: slug.map(str::to_owned),
        why,
    });
}

/// A reference resolved: a card of this file (by slug) or a stored card of the goal.
#[derive(Clone, Copy)]
enum Target<'a> {
    New(usize),
    Stored(&'a Card),
}

/// What intake knows about the submitted cards and the goal's stored ones.
struct Cards<'a> {
    specs: &'a [CardSpec],
    by_slug: HashMap<&'a str, usize>,
    old_by_ref: HashMap<&'a str, &'a Card>,
}

impl<'a> Cards<'a> {
    fn resolve(&self, reference: &str) -> Option<Target<'a>> {
        if let Some(&i) = self.by_slug.get(reference) {
            return Some(Target::New(i));
        }
        self.old_by_ref.get(reference).map(|c| Target::Stored(c))
    }

    fn spec(&self, t: Target<'a>) -> &'a CardSpec {
        match t {
            Target::New(i) => &self.specs[i],
            Target::Stored(c) => &c.spec,
        }
    }
}

/// Cards `spec` starts after: its `depends_on` and, for a build card, its test card.
fn waits_for(spec: &CardSpec) -> Vec<&str> {
    let mut refs: Vec<&str> = spec.depends_on.iter().map(String::as_str).collect();
    if spec.kind == CardKind::Build
        && let Some(acc) = &spec.acceptance
    {
        refs.push(&acc.card);
    }
    refs
}

/// Every card `spec` waits for, transitively. `resolve` gives a key that tells cards apart.
fn prior_specs<'a, F>(spec: &'a CardSpec, resolve: F) -> Vec<&'a CardSpec>
where
    F: Fn(&str) -> Option<(usize, &'a CardSpec)>,
{
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<&str> = waits_for(spec);
    while let Some(r) = stack.pop() {
        let Some((key, target)) = resolve(r) else {
            continue;
        };
        if !seen.insert(key) {
            continue;
        }
        out.push(target);
        stack.extend(waits_for(target));
    }
    out
}

fn prior_in<'a>(cards: &Cards<'a>, spec: &'a CardSpec) -> Vec<&'a CardSpec> {
    // New cards and stored cards are told apart by index and address.
    prior_specs(spec, |r| {
        cards.resolve(r).map(|t| match t {
            Target::New(i) => (i, &cards.specs[i]),
            Target::Stored(c) => (usize::MAX - std::ptr::from_ref(c) as usize, &c.spec),
        })
    })
}

/// A `context_files` entry (a path, a directory or a glob) names something in `paths`.
fn in_tree(entry: &str, paths: &HashSet<&str>) -> bool {
    if paths.contains(entry) {
        return true;
    }
    let glob = norm_glob(entry);
    if is_literal(&glob) {
        let dir = format!("{entry}/");
        return paths.iter().any(|p| p.starts_with(&dir));
    }
    paths.iter().any(|p| glob_match(p, &glob, false))
}

/// Literal owns paths of a non-plan card that would add a root or `src/` module with a
/// standard library name the tree does not have yet. Runner-imported names are refused
/// whatever the tree (the protected-file checks).
fn new_stdlib_paths<'a>(spec: &'a CardSpec, paths: &HashSet<&str>) -> Vec<&'a str> {
    if spec.kind == CardKind::Plan {
        return Vec::new();
    }
    spec.owns_paths
        .iter()
        .map(String::as_str)
        .filter(|g| {
            is_literal(g)
                && prot::is_stdlib_module(g)
                && !prot::is_import_hijack(g, true, NO_ROOTS, NO_NAMES)
                && !paths.contains(g)
        })
        .collect()
}

/// Owns globs of `spec` and of every stored card it waits for, transitively: what may exist
/// once its run ends (DN-14, DN-18).
#[must_use]
pub fn provided_paths(spec: &CardSpec, stored: &[Card]) -> Vec<String> {
    let by_id: HashMap<&str, (usize, &CardSpec)> = stored
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id.as_str(), (i, &c.spec)))
        .collect();
    let prior = prior_specs(spec, |r| by_id.get(r).copied());
    std::iter::once(spec)
        .chain(prior)
        .flat_map(|s| s.owns_paths.iter().map(|g| norm_glob(g)))
        .collect()
}

/// A problem with a card's start tree (DN-14).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseTreeProblem {
    /// Context files neither the tree nor the card's own owns paths have (the first five).
    ContextMissing(Vec<String>),
    /// Owns paths that would add a standard-library-named module (the first five).
    NewStdlib(Vec<String>),
}

/// DN-14 on a card's start tree: empty when fine.
#[must_use]
pub fn base_tree_problems<S: AsRef<str>>(spec: &CardSpec, paths: &[S]) -> Vec<BaseTreeProblem> {
    let tree: HashSet<&str> = paths.iter().map(AsRef::as_ref).collect();
    let own: Vec<String> = spec.owns_paths.iter().map(|g| norm_glob(g)).collect();
    let missing: Vec<String> = spec
        .context_files
        .iter()
        .filter(|c| {
            !in_tree(c, &tree)
                && !own
                    .iter()
                    .any(|g| globs_may_overlap(&norm_glob(c), g, true))
        })
        .take(5)
        .cloned()
        .collect();
    let mut out = Vec::new();
    if !missing.is_empty() {
        out.push(BaseTreeProblem::ContextMissing(missing));
    }
    let stdlib: Vec<String> = new_stdlib_paths(spec, &tree)
        .into_iter()
        .take(5)
        .map(str::to_owned)
        .collect();
    if !stdlib.is_empty() {
        out.push(BaseTreeProblem::NewStdlib(stdlib));
    }
    out
}

/// Path-like tokens of instructions (`calc.py` followed by a Korean particle gives `calc.py`).
static PATH_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_][A-Za-z0-9_./-]*").expect("static pattern"));
/// At most this many instruction notes per card.
pub const INSTRUCTION_NOTES_MAX: usize = 5;

fn check_base_tree(
    cards: &Cards<'_>,
    base: &HashSet<&str>,
    errors: &mut Vec<IntakeError>,
    notes: &mut [Vec<Note>],
) {
    for (n, s) in cards.specs.iter().enumerate() {
        let prior = prior_in(cards, s);
        let provided: Vec<String> = std::iter::once(s)
            .chain(prior.iter().copied())
            .flat_map(|sp| sp.owns_paths.iter().map(|g| norm_glob(g)))
            .collect();
        for c in &s.context_files {
            if in_tree(c, base)
                || provided
                    .iter()
                    .any(|g| globs_may_overlap(&norm_glob(c), g, true))
            {
                continue;
            }
            err(
                errors,
                Code::ContextMissing,
                Some(&s.slug),
                Why::ContextMissing(c.clone()),
            );
        }
        let plan_owns: Vec<&str> = prior
            .iter()
            .filter(|sp| sp.kind == CardKind::Plan)
            .flat_map(|sp| sp.owns_paths.iter().map(String::as_str))
            .collect();
        for g in new_stdlib_paths(s, base) {
            if plan_owns.iter().any(|pg| glob_covers(pg, g, false)) {
                continue; // a plan card before it makes the module
            }
            err(
                errors,
                Code::NewStdlib,
                Some(&s.slug),
                Why::NewStdlib(g.to_owned()),
            );
        }
        // Instructions: files main has that the card does not name (notes only).
        let acc: &[String] = s.acceptance.as_ref().map_or(&[], |a| &a.paths);
        let mine: Vec<String> = s
            .owns_paths
            .iter()
            .chain(&s.context_files)
            .chain(acc)
            .map(|g| norm_glob(g))
            .collect();
        let mut tokens: Vec<&str> = Vec::new();
        for m in PATH_TOKEN_RE.find_iter(&s.instructions) {
            let t = m.as_str().trim_end_matches('.');
            if !tokens.contains(&t) {
                tokens.push(t);
            }
        }
        let mut found = 0;
        for tok in tokens {
            if found >= INSTRUCTION_NOTES_MAX {
                break;
            }
            // As the reference does, though a token never starts with `./`.
            let path = tok.strip_prefix("./").unwrap_or(tok);
            if !base.contains(path) {
                continue;
            }
            if s.kind == CardKind::Build && is_test_file(path, NO_ROOTS) {
                found += 1;
                notes[n].push(Note::InstructionTestFile(path.to_owned()));
            } else if !matches_any(path, &mine, false) {
                found += 1;
                notes[n].push(Note::InstructionOutside(path.to_owned()));
            }
        }
    }
}

/// A cycle as `[a, b, ..., a]`, or `None`. Self-edges count.
fn find_cycle(edges: &[Vec<usize>]) -> Option<Vec<usize>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Color {
        White,
        Grey,
        Black,
    }
    fn visit(
        n: usize,
        edges: &[Vec<usize>],
        color: &mut [Color],
        stack: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        color[n] = Color::Grey;
        stack.push(n);
        for &m in &edges[n] {
            if color[m] == Color::Grey {
                let at = stack
                    .iter()
                    .position(|&x| x == m)
                    .expect("grey is on the stack");
                let mut ring = stack[at..].to_vec();
                ring.push(m);
                return Some(ring);
            }
            if color[m] == Color::White
                && let Some(found) = visit(m, edges, color, stack)
            {
                return Some(found);
            }
        }
        stack.pop();
        color[n] = Color::Black;
        None
    }
    let mut color = vec![Color::White; edges.len()];
    let mut stack = Vec::new();
    for n in 0..edges.len() {
        if color[n] == Color::White
            && let Some(found) = visit(n, edges, &mut color, &mut stack)
        {
            return Some(found);
        }
    }
    None
}

/// The refusal of `specs`, which name each other by slug, when some wait for each other.
pub(crate) fn cycle(specs: &[CardSpec]) -> Option<IntakeError> {
    let at: HashMap<&str, usize> = (specs.iter().enumerate())
        .map(|(n, s)| (s.slug.as_str(), n))
        .collect();
    let known = |s| waits_for(s).into_iter().filter_map(|r| at.get(r).copied());
    let edges: Vec<Vec<usize>> = specs.iter().map(|s| known(s).collect()).collect();
    find_cycle(&edges).map(|ring| ring_error(specs, &ring))
}

fn ring_error(specs: &[CardSpec], ring: &[usize]) -> IntakeError {
    let names: Vec<String> = ring.iter().map(|&i| specs[i].slug.clone()).collect();
    IntakeError {
        code: Code::Cycle,
        slug: Some(names[0].clone()),
        why: Why::Cycle(names),
    }
}

/// Card -> every submitted card it must wait for, transitively (no cycles by now).
fn reach(edges: &[Vec<usize>]) -> Vec<HashSet<usize>> {
    fn walk(n: usize, edges: &[Vec<usize>], out: &mut [Option<HashSet<usize>>]) -> HashSet<usize> {
        if let Some(done) = &out[n] {
            return done.clone();
        }
        out[n] = Some(HashSet::new());
        let mut acc = HashSet::new();
        for &m in &edges[n] {
            acc.insert(m);
            acc.extend(walk(m, edges, out));
        }
        out[n] = Some(acc.clone());
        acc
    }
    let mut out = vec![None; edges.len()];
    for n in 0..edges.len() {
        walk(n, edges, &mut out);
    }
    out.into_iter().map(Option::unwrap_or_default).collect()
}

/// Stands for any text a wildcard fills in ([`names_only_test_files`]).
const WITNESS: &str = "\0";

static WILD_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[*?]+").expect("static pattern"));

/// Whether every path `glob` names is a test file, decided on one witness path (each `**`
/// segment and each run of `*`/`?` becomes [`WITNESS`]). Sound, not complete.
fn names_only_test_files(glob: &str) -> bool {
    let segs: Vec<String> = norm_glob(glob)
        .split('/')
        .map(|seg| {
            if seg == "**" {
                WITNESS.to_owned()
            } else {
                WILD_RUN.replace_all(seg, WITNESS).into_owned()
            }
        })
        .collect();
    is_test_file(&segs.join("/"), NO_ROOTS)
}

/// The card's glob names only protected files: literal and protected, or covered by it.
fn inside(glob: &str, protected_glob: &str) -> bool {
    if is_literal(glob) {
        glob_match(glob, protected_glob, true)
    } else {
        glob_covers(protected_glob, glob, true)
    }
}

/// Whether a plan card's glob plainly reaches protected files (§9.3 size floor).
fn plan_touches_protected(glob: &str, all_acceptance: &[(String, String)]) -> bool {
    if is_literal(glob) && (prot::is_pyproject(glob) || prot::is_package_json(glob)) {
        return true;
    }
    if prot::protected().any(|(pg, _)| {
        inside(glob, pg) || (!pg.starts_with("**/") && globs_may_overlap(glob, pg, true))
    }) {
        return true;
    }
    all_acceptance
        .iter()
        .any(|(ag, _)| globs_may_overlap(glob, ag, true))
}

#[allow(clippy::too_many_lines)]
fn check_paths(
    cards: &Cards<'_>,
    acceptance_paths: &[Vec<String>],
    edges: &[Vec<usize>],
    all_acceptance: &[(String, String)],
    errors: &mut Vec<IntakeError>,
    notes: &mut [Vec<Note>],
    raised: &mut HashSet<usize>,
) {
    let specs = cards.specs;
    let reach = reach(edges);
    // (a) Cards that may run at the same time must not share owns paths.
    for (i, a) in specs.iter().enumerate() {
        for (j, b) in specs.iter().enumerate().skip(i + 1) {
            if reach[i].contains(&j) || reach[j].contains(&i) {
                continue;
            }
            let pair = a.owns_paths.iter().find_map(|ga| {
                b.owns_paths
                    .iter()
                    .find(|gb| globs_may_overlap(ga, gb, true))
                    .map(|gb| (ga, gb))
            });
            if let Some((ga, gb)) = pair {
                err(
                    errors,
                    Code::Overlap,
                    Some(&a.slug),
                    Why::OwnsOverlap(a.slug.clone(), b.slug.clone(), ga.clone(), gb.clone()),
                );
            }
        }
    }

    for (n, s) in specs.iter().enumerate() {
        let slug = Some(s.slug.as_str());
        // (b) Build and chore cards stay off every acceptance path.
        if matches!(s.kind, CardKind::Build | CardKind::Chore) {
            for g in &s.owns_paths {
                if let Some((ag, _)) = all_acceptance
                    .iter()
                    .find(|(ag, _)| globs_may_overlap(g, ag, true))
                {
                    err(
                        errors,
                        Code::AcceptanceOverlap,
                        slug,
                        Why::OwnsAcceptance(g.clone(), ag.clone()),
                    );
                }
            }
        }
        // A build card may not add, change or delete test files (§8.1 item 1).
        if s.kind == CardKind::Build {
            for g in &s.owns_paths {
                if names_only_test_files(g) {
                    err(errors, Code::TestFile, slug, Why::OnlyTestFiles(g.clone()));
                }
            }
        }
        // (c) A test card owns its acceptance paths and nothing else.
        if s.kind == CardKind::Test {
            let ap = &acceptance_paths[n];
            if ap.is_empty() {
                err(errors, Code::TestOwns, slug, Why::TestNothingToWrite);
            }
            for g in &s.owns_paths {
                if !ap.iter().any(|a| glob_covers(a, g, false)) {
                    err(
                        errors,
                        Code::TestOwns,
                        slug,
                        Why::TestOwnsOutside(g.clone()),
                    );
                }
            }
            if let Some(acc) = &s.acceptance {
                for g in &acc.paths {
                    if !s.owns_paths.iter().any(|o| glob_covers(o, g, false)) {
                        err(
                            errors,
                            Code::TestOwns,
                            slug,
                            Why::AcceptanceOutsideOwns(g.clone()),
                        );
                    }
                }
            }
            for (g, owner) in all_acceptance {
                if owner != &s.slug && s.owns_paths.iter().any(|o| globs_may_overlap(o, g, true)) {
                    err(
                        errors,
                        Code::AcceptanceOverlap,
                        slug,
                        Why::OtherAcceptance(owner.clone(), g.clone()),
                    );
                }
            }
        }
        // Build acceptance paths must be written by the named test card.
        if s.kind == CardKind::Build
            && let Some(acc) = &s.acceptance
        {
            let t_owns: &[String] = cards
                .resolve(&acc.card)
                .map_or(&[], |t| &cards.spec(t).owns_paths);
            for g in &acc.paths {
                if !t_owns.iter().any(|o| glob_covers(o, g, false)) {
                    err(
                        errors,
                        Code::TestOwns,
                        slug,
                        Why::AcceptanceOutsideTestCard(g.clone(), acc.card.clone()),
                    );
                }
            }
        }
        // Protected files (§9.3, §7.2).
        for g in &s.owns_paths {
            if CONTROL_GLOBS.iter().any(|c| inside(g, c)) {
                err(errors, Code::Control, slug, Why::ControlFile(g.clone()));
                continue;
            }
            if s.kind == CardKind::Plan {
                continue;
            }
            if let Some((_, reason)) =
                prot::protected().find(|(pg, r)| *r != CONTROL && inside(g, pg))
            {
                err(
                    errors,
                    Code::Protected,
                    slug,
                    Why::ProtectedFile(g.clone(), reason),
                );
            } else if prot::is_import_hijack(g, false, NO_ROOTS, NO_NAMES) {
                err(errors, Code::Protected, slug, Why::HijackFile(g.clone()));
            } else if prot::is_import_hijack(g, true, NO_ROOTS, NO_NAMES) {
                err(errors, Code::Protected, slug, Why::RunnerModule(g.clone()));
            }
        }
        if s.kind == CardKind::Plan
            && matches!(s.size_planned, Size::Trivial | Size::Small)
            && s.owns_paths
                .iter()
                .any(|g| plan_touches_protected(g, all_acceptance))
        {
            raised.insert(n);
            notes[n].push(Note::SizeRaised);
        }
    }
}

/// Build cards that share one test card split its acceptance paths (§3.1, §8.1 item 3).
/// Stored build cards that are cancelled or merged do not count.
fn check_shared_test_card(cards: &Cards<'_>, repo_cards: &[&Card], errors: &mut Vec<IntakeError>) {
    #[derive(PartialEq)]
    enum Key {
        New(usize),
        Id(String),
    }
    let mut claimed: Vec<(Key, String, Vec<String>)> = Vec::new();
    for c in repo_cards {
        if c.spec.kind == CardKind::Build
            && let Some(acc) = &c.spec.acceptance
            && !matches!(c.state, CardState::Cancelled | CardState::Merged)
        {
            claimed.push((Key::Id(acc.card.clone()), c.id.clone(), acc.paths.clone()));
        }
    }
    for s in cards.specs {
        let Some(acc) = &s.acceptance else { continue };
        if s.kind != CardKind::Build {
            continue;
        }
        let key = match cards.resolve(&acc.card) {
            Some(Target::New(i)) => Key::New(i),
            Some(Target::Stored(c)) => Key::Id(c.id.clone()),
            None => continue, // already refused as bad_acceptance_card
        };
        for (other_key, other, paths) in &claimed {
            if *other_key != key {
                continue;
            }
            let pair = acc.paths.iter().find_map(|g| {
                paths
                    .iter()
                    .find(|h| globs_may_overlap(g, h, true))
                    .map(|h| (g, h))
            });
            if let Some((g, h)) = pair {
                err(
                    errors,
                    Code::AcceptanceOverlap,
                    Some(&s.slug),
                    Why::SharedTestCard(g.clone(), other.clone(), h.clone()),
                );
            }
        }
        claimed.push((key, s.slug.clone(), acc.paths.clone()));
    }
}

/// Whether a build card's test id covers a test card's own one: equal or a `::`-suffix,
/// with or without pytest parameters (or the other way round: a short own id).
pub(crate) fn same_test(build_id: &str, own_id: &str) -> bool {
    let suffix = format!("::{build_id}");
    if [own_id, strip_params(own_id)]
        .iter()
        .any(|x| *x == build_id || x.ends_with(&suffix))
    {
        return true;
    }
    build_id.ends_with(&format!("::{own_id}"))
}

/// A non-end-to-end test card's own test ids (§3.2 item 3): its tests reach main only with
/// the build card whose criteria run them.
fn check_own_test_ids(
    s: &CardSpec,
    claimed: &HashSet<String>,
    build_paths: &[String],
    errors: &mut Vec<IntakeError>,
) {
    let Some(acc) = &s.acceptance else { return };
    if acc.test_ids.is_empty() {
        return;
    }
    let slug = Some(s.slug.as_str());
    if let Some(shared) = acc
        .paths
        .iter()
        .find(|g| !build_paths.iter().any(|b| globs_may_overlap(b, g, true)))
    {
        let own: Vec<String> = acc.test_ids.iter().take(5).cloned().collect();
        err(
            errors,
            Code::UnclaimedTestIds,
            slug,
            Why::OwnPathUnclaimed(shared.clone(), own),
        );
        return;
    }
    for t in &acc.test_ids {
        if claimed.iter().any(|b| same_test(b, t)) {
            continue;
        }
        let mut cases: Vec<&String> = claimed
            .iter()
            .filter(|b| same_test(strip_params(b), t))
            .collect();
        cases.sort();
        let why = if cases.is_empty() {
            Why::OwnIdUnclaimed(t.clone())
        } else {
            Why::OwnIdOnlyCases(t.clone(), cases.into_iter().take(3).cloned().collect())
        };
        err(errors, Code::UnclaimedTestIds, slug, why);
    }
}

/// Issues ids when every check passed: card ids in file order, then one lineage id per new
/// lineage.
pub trait IssueId {
    fn issue(&mut self, kind: Kind) -> String;
}

impl<F: FnMut(Kind) -> String> IssueId for F {
    fn issue(&mut self, kind: Kind) -> String {
        self(kind)
    }
}

/// What intake reads of the repo's main.
#[derive(Clone, Debug, Default)]
pub struct Base {
    /// Every file.
    pub paths: Vec<String>,
    /// The decision records in force (§10).
    pub decisions: Vec<Decision>,
}

/// What intake reads besides the cards.
pub struct IntakeInput<'a> {
    pub goal: &'a Goal,
    /// Cards already stored for the goal's repo (other repos' cards are left out).
    pub existing_cards: &'a [Card],
    pub lineages: &'a [LineageInfo],
    pub now: f64,
    /// `None`: not read, the checks against it are skipped.
    pub base: Option<&'a Base>,
    /// The cards repair a goal that launched with its end-to-end card. A person may have
    /// skipped that card since, so none is asked for.
    pub repair: bool,
}

/// §3.2 items 1-5 plus lineage attachment. All or nothing.
///
/// References (`depends_on`, `acceptance.card`) resolve to cards of this file or to stored
/// cards of the same goal, by slug or id. Acceptance paths of every non-cancelled stored card
/// of the repo stay off-limits to build and chore cards. `issue_id` is called only when every
/// check passed.
#[allow(clippy::too_many_lines)]
pub fn intake(
    specs: &[CardSpec],
    input: &IntakeInput<'_>,
    issue_id: &mut dyn IssueId,
) -> IntakeResult {
    let goal = input.goal;
    let mut errors = Vec::new();
    if matches!(goal.state, GoalState::Done | GoalState::Cancelled) {
        err(
            &mut errors,
            Code::Goal,
            None,
            Why::GoalClosed(goal.id.clone()),
        );
        return IntakeResult::refused(errors);
    }
    if specs.is_empty() {
        err(&mut errors, Code::EmptyFile, None, Why::NoCards);
        return IntakeResult::refused(errors);
    }
    if specs.len() > MAX_CARDS {
        err(&mut errors, Code::TooMany, None, Why::TooManyAtOnce);
        return IntakeResult::refused(errors);
    }

    // Item 1: schema.
    for s in specs {
        errors.extend(validate_spec(s));
    }
    errors.extend(duplicate_slugs(specs));
    if !errors.is_empty() {
        return IntakeResult::refused(errors);
    }

    let repo_cards: Vec<&Card> = input
        .existing_cards
        .iter()
        .filter(|c| c.repo_id == goal.repo_id)
        .collect();
    let goal_cards: Vec<&Card> = repo_cards
        .iter()
        .copied()
        .filter(|c| c.goal_id == goal.id)
        .collect();
    let mut old_by_ref: HashMap<&str, &Card> = HashMap::new();
    for c in &goal_cards {
        old_by_ref.insert(&c.id, c);
        old_by_ref.entry(&c.spec.slug).or_insert(c);
    }
    for s in specs {
        if old_by_ref.contains_key(s.slug.as_str()) {
            err(&mut errors, Code::SlugTaken, Some(&s.slug), Why::SlugTaken);
        }
    }
    if !errors.is_empty() {
        return IntakeResult::refused(errors);
    }

    let cards = Cards {
        specs,
        by_slug: specs
            .iter()
            .enumerate()
            .map(|(i, s)| (s.slug.as_str(), i))
            .collect(),
        old_by_ref,
    };

    // References, and the edges among submitted cards (item 1 cycle check).
    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); specs.len()];
    for (n, s) in specs.iter().enumerate() {
        let slug = Some(s.slug.as_str());
        for r in &s.depends_on {
            match cards.resolve(r) {
                None => err(
                    &mut errors,
                    Code::Ref,
                    slug,
                    Why::DependencyMissing(r.clone()),
                ),
                Some(Target::Stored(c)) if c.state == CardState::Cancelled => err(
                    &mut errors,
                    Code::Ref,
                    slug,
                    Why::DependencyCancelled(r.clone()),
                ),
                Some(Target::New(i)) => edges[n].push(i),
                Some(Target::Stored(_)) => {}
            }
        }
        if s.kind == CardKind::Build
            && let Some(acc) = &s.acceptance
        {
            let r = &acc.card;
            let code = Code::AcceptanceCard;
            match cards.resolve(r) {
                None => err(
                    &mut errors,
                    code,
                    slug,
                    Why::AcceptanceCardMissing(r.clone()),
                ),
                Some(t) if cards.spec(t).kind != CardKind::Test => {
                    err(
                        &mut errors,
                        code,
                        slug,
                        Why::AcceptanceCardNotTest(r.clone()),
                    );
                }
                Some(Target::Stored(c)) if c.state == CardState::Cancelled => {
                    err(
                        &mut errors,
                        code,
                        slug,
                        Why::AcceptanceCardCancelled(r.clone()),
                    );
                }
                Some(t) if cards.spec(t).end_to_end => {
                    // The end-to-end tests merge alone after every build.
                    err(&mut errors, code, slug, Why::AcceptanceCardEndToEnd);
                }
                Some(Target::New(i)) => edges[n].push(i),
                Some(Target::Stored(_)) => {}
            }
        }
    }
    if let Some(ring) = find_cycle(&edges) {
        errors.push(ring_error(specs, &ring));
    }
    if !errors.is_empty() {
        return IntakeResult::refused(errors);
    }

    // Acceptance paths per test card (AP(T) of item 2).
    let mut acceptance_paths: Vec<Vec<String>> = specs
        .iter()
        .map(|s| match (&s.kind, &s.acceptance) {
            (CardKind::Test, Some(acc)) => acc.paths.clone(),
            _ => Vec::new(),
        })
        .collect();
    let mut named: HashSet<usize> = HashSet::new();
    let mut claimed: HashMap<usize, HashSet<String>> = HashMap::new();
    let mut build_paths: HashMap<usize, Vec<String>> = HashMap::new();
    for s in specs {
        if s.kind == CardKind::Build
            && let Some(acc) = &s.acceptance
            && let Some(Target::New(t)) = cards.resolve(&acc.card)
        {
            acceptance_paths[t].extend(acc.paths.iter().cloned());
            named.insert(t);
            claimed
                .entry(t)
                .or_default()
                .extend(acc.test_ids.iter().cloned());
            build_paths
                .entry(t)
                .or_default()
                .extend(acc.paths.iter().cloned());
        }
    }
    // A non-e2e test card writes the acceptance tests of build cards and merges with them:
    // a new test card comes with its build card.
    for (n, s) in specs.iter().enumerate() {
        if s.kind == CardKind::Test && !s.end_to_end && !named.contains(&n) {
            err(
                &mut errors,
                Code::AcceptanceCard,
                Some(&s.slug),
                Why::TestCardUnused,
            );
        }
    }
    let empty = HashSet::new();
    for (n, s) in specs.iter().enumerate() {
        if s.kind == CardKind::Test && !s.end_to_end && named.contains(&n) && s.acceptance.is_some()
        {
            check_own_test_ids(
                s,
                claimed.get(&n).unwrap_or(&empty),
                build_paths.get(&n).map_or(&[], Vec::as_slice),
                &mut errors,
            );
        }
    }

    // (glob, owner slug or id)
    let mut all_acceptance: Vec<(String, String)> = Vec::new();
    for c in &repo_cards {
        if c.state != CardState::Cancelled
            && let Some(acc) = &c.spec.acceptance
        {
            let owner = if c.spec.kind == CardKind::Build {
                &acc.card
            } else {
                &c.id
            };
            all_acceptance.extend(acc.paths.iter().map(|g| (g.clone(), owner.clone())));
        }
    }
    for s in specs {
        if let Some(acc) = &s.acceptance {
            let owner = if s.kind == CardKind::Test {
                &s.slug
            } else {
                &acc.card
            };
            all_acceptance.extend(acc.paths.iter().map(|g| (g.clone(), owner.clone())));
        }
    }

    let mut notes: Vec<Vec<Note>> = vec![Vec::new(); specs.len()];
    let mut raised: HashSet<usize> = HashSet::new();
    check_paths(
        &cards,
        &acceptance_paths,
        &edges,
        &all_acceptance,
        &mut errors,
        &mut notes,
        &mut raised,
    );
    check_shared_test_card(&cards, &repo_cards, &mut errors);
    if let Some(base) = input.base {
        let paths: HashSet<&str> = base.paths.iter().map(String::as_str).collect();
        check_base_tree(&cards, &paths, &mut errors, &mut notes);
        for s in specs {
            let applying = decisions::applying(&base.decisions, s);
            if let Some(numbers) = decisions::leaving_nothing(&applying, s) {
                let why = Why::ForbiddenByDecision(numbers);
                err(&mut errors, Code::Protected, Some(&s.slug), why);
            }
        }
    }

    // Item 4: exactly one end-to-end acceptance card per goal.
    let e2e_old: Vec<&str> = goal_cards
        .iter()
        .filter(|c| c.spec.end_to_end && c.state != CardState::Cancelled)
        .map(|c| c.id.as_str())
        .collect();
    let e2e_new: Vec<&str> = specs
        .iter()
        .filter(|s| s.end_to_end)
        .map(|s| s.slug.as_str())
        .collect();
    match e2e_old.len() + e2e_new.len() {
        0 if !input.repair => err(&mut errors, Code::E2eMissing, None, Why::EndToEndMissing),
        0 | 1 => {}
        _ => {
            let names = e2e_old
                .iter()
                .chain(&e2e_new)
                .map(|s| (*s).to_owned())
                .collect();
            err(
                &mut errors,
                Code::E2eDup,
                e2e_new.first().copied(),
                Why::EndToEndDuplicate(names),
            );
        }
    }

    // Item 5: effect within the goal's permission.
    let ceiling = goal
        .allowed_effects
        .iter()
        .map(|e| e.rank())
        .max()
        .unwrap_or(0);
    for s in specs {
        let slug = Some(s.slug.as_str());
        let eff = s.effect_request;
        if eff == Effect::Se4 {
            err(&mut errors, Code::Se4, slug, Why::Se4);
        } else if eff == Effect::Se3 {
            err(&mut errors, Code::Se3, slug, Why::Se3);
        } else if eff.rank() > ceiling {
            err(&mut errors, Code::Effect, slug, Why::EffectAboveGoal(eff));
        }
    }
    if !errors.is_empty() {
        return IntakeResult::refused(errors);
    }

    accept(
        &cards,
        goal,
        input.lineages,
        issue_id,
        notes,
        &raised,
        input.now,
    )
}

/// The order lineages are joined in: the lowest number first, then stored order.
fn lineage_order(lid: &str, position: usize) -> (u64, usize) {
    // `^L(\d+)$` also takes a final newline.
    let text = lid.strip_suffix('\n').unwrap_or(lid);
    match parse_id(text, Some(Kind::Lineage)) {
        Ok((_, n)) if n < 1 << 62 => (n, position),
        _ => (1 << 62, position),
    }
}

struct LView {
    /// A lineage id, or `new:<n>` before ids are issued.
    key: String,
    owns: Vec<String>,
    test_ids: HashSet<String>,
    held: bool,
    order: (u64, usize),
}

/// Lineage attachment (§3.1, §5) and id issue. Runs only after every check passed.
#[allow(clippy::too_many_lines)]
fn accept(
    cards: &Cards<'_>,
    goal: &Goal,
    lineages: &[LineageInfo],
    issue_id: &mut dyn IssueId,
    mut notes: Vec<Vec<Note>>,
    raised: &HashSet<usize>,
    now: f64,
) -> IntakeResult {
    let specs = cards.specs;
    let mut views: Vec<LView> = lineages
        .iter()
        .enumerate()
        .map(|(i, li)| LView {
            key: li.id.clone(),
            owns: li.owns_paths.clone(),
            test_ids: li.test_ids.iter().cloned().collect(),
            held: li.held,
            order: lineage_order(&li.id, i),
        })
        .collect();
    let mut new_count = 0;
    // Per card: (view index, new lineage, held keys, other keys).
    let mut placement: Vec<(usize, bool, Vec<String>, Vec<String>)> = Vec::new();
    for s in specs {
        // Only build cards match lineages by test id: a test card's lineage is its
        // acceptance paths.
        let tids: HashSet<String> = match (&s.kind, &s.acceptance) {
            (CardKind::Build, Some(acc)) => acc.test_ids.iter().cloned().collect(),
            _ => HashSet::new(),
        };
        let hits: Vec<usize> = views
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                !tids.is_disjoint(&v.test_ids)
                    || s.owns_paths
                        .iter()
                        .any(|a| v.owns.iter().any(|b| globs_may_overlap(a, b, true)))
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(&join) = hits.iter().min_by_key(|&&i| views[i].order) {
            let held = hits
                .iter()
                .filter(|&&i| views[i].held)
                .map(|&i| views[i].key.clone())
                .collect();
            let others = hits
                .iter()
                .filter(|&&i| i != join)
                .map(|&i| views[i].key.clone())
                .collect();
            // The joined lineage's footprint grows, so later cards of this file see it.
            views[join].owns.extend(s.owns_paths.iter().cloned());
            views[join].test_ids.extend(tids);
            placement.push((join, false, held, others));
        } else {
            new_count += 1;
            views.push(LView {
                key: format!("new:{new_count}"),
                owns: s.owns_paths.clone(),
                test_ids: tids,
                held: false,
                order: (1 << 63, new_count),
            });
            placement.push((views.len() - 1, true, Vec::new(), Vec::new()));
        }
    }

    let card_ids: Vec<String> = specs.iter().map(|_| issue_id.issue(Kind::Card)).collect();
    let mut new_ids: HashMap<String, String> = HashMap::new();
    for v in &views {
        if v.key.starts_with("new:") {
            let id = issue_id.issue(Kind::Lineage);
            new_ids.insert(v.key.clone(), id);
        }
    }
    let lid = |key: &str| new_ids.get(key).cloned().unwrap_or_else(|| key.to_owned());
    let ref_id = |r: &str| match cards.by_slug.get(r) {
        Some(&i) => card_ids[i].clone(),
        None => cards.old_by_ref[r].id.clone(),
    };

    let mut accepted = Vec::new();
    for (n, s) in specs.iter().enumerate() {
        let (view, is_new, held, others) = &placement[n];
        let mut spec = s.clone();
        spec.depends_on = s.depends_on.iter().map(|r| ref_id(r)).collect();
        if let Some(acc) = &s.acceptance {
            let card = if s.kind == CardKind::Test {
                card_ids[n].clone()
            } else {
                ref_id(&acc.card)
            };
            spec.acceptance = Some(Acceptance {
                card,
                ..acc.clone()
            });
        }
        if raised.contains(&n) {
            spec.size_planned = Size::Standard;
        }
        let mut card_notes = std::mem::take(&mut notes[n]);
        let view_id = lid(&views[*view].key);
        if !others.is_empty() {
            card_notes.push(Note::JoinedOldest(
                view_id.clone(),
                others.iter().map(|o| lid(o)).collect(),
            ));
        }
        let held_ids: Vec<String> = held.iter().map(|h| lid(h)).collect();
        if !held.is_empty() {
            card_notes.push(Note::HeldLineages(held_ids.clone()));
        }
        let mut card = Card::new(
            &card_ids[n],
            &goal.id,
            &goal.repo_id,
            &view_id,
            spec,
            CardState::Waiting,
        );
        card.created_at = now;
        accepted.push(AcceptedCard {
            card,
            new_lineage: *is_new,
            blocked_by_hold: !held.is_empty(),
            held_lineages: held_ids,
            also_overlapped: others.iter().map(|o| lid(o)).collect(),
            notes: card_notes,
        });
    }
    let new_lineages = views
        .iter()
        .filter_map(|v| {
            new_ids.get(&v.key).map(|id| {
                let mut test_ids: Vec<String> = v.test_ids.iter().cloned().collect();
                test_ids.sort();
                LineageInfo {
                    id: id.clone(),
                    owns_paths: v.owns.clone(),
                    test_ids,
                    held: false,
                }
            })
        })
        .collect();
    IntakeResult {
        errors: Vec::new(),
        cards: accepted,
        new_lineages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn witness_path_and_same_test() {
        assert!(names_only_test_files("tests/"));
        assert!(names_only_test_files("pkg/test_*.py"));
        assert!(!names_only_test_files("src/*.py"));
        assert!(same_test("t.py::test_a", "t.py::test_a[1]"));
        assert!(same_test("test_a", "t.py::test_a"));
        assert!(same_test("t.py::C::test_a", "test_a"));
        assert!(!same_test("t.py::test_ab", "t.py::test_a"));
        // The titles of JavaScript have no parameters.
        assert!(!same_test("t.test.ts::rows", "t.test.ts::rows[0]"));
        assert!(same_test("t.test.ts::rows[0]", "t.test.ts::rows[0]"));
    }

    #[test]
    fn a_ring_is_reported_from_its_first_card() {
        let edges = vec![vec![1], vec![2], vec![1]];
        assert_eq!(find_cycle(&edges), Some(vec![1, 2, 1]));
        assert_eq!(find_cycle(&[vec![0]]), Some(vec![0, 0]));
        assert_eq!(find_cycle(&[vec![1], vec![]]), None);
    }
}
