//! Which of the person's confirmed skills fit a design or a card (DESIGN.md §24.4). Fixed rules
//! and no model call: a skill fits when its name and description share [`FIT`] words with what
//! is known of the work. Words that any work has do not count.

use std::collections::BTreeSet;

use orch_contract::{ArtifactForm, Blueprint, PlanPreview, PlaybookKind};
use orch_store::{Connection, StoreError};

use super::{MAX_PROMPT_SKILLS, Usable, render, usable};
use crate::model::{Card, CardSpec, kind_str};
use crate::phase0::gate;
use crate::stacks::Stack;

const FIT: usize = 2;
/// The design names the skills its cards choose from.
const MAX_DESIGN_SKILLS: usize = 6;

const COMMON: &str = "a about add after all an and any app are as ask at automatically be before \
    but by can card change check code create do each every existing file for from get give goal \
    guide have help how if in instruction into is it its keep line make manager may more must my \
    name need new no not of on one only or other our output part path project provide read \
    request result run same set should show skill so such support task text than that the \
    their them then these they thing this to tool turn up us use used user using want way we \
    what when whenever where which who will with work write you your";

/// The skills a goal of this design can use, the best first (screen 1 ②).
pub(crate) fn of_design(conn: &Connection, bp: &Blueprint) -> Result<Vec<String>, StoreError> {
    let mut words = about(bp);
    let mut say = |text: &str| words.extend(words_of(text));
    say(&bp.summary.headline.text);
    for s in &bp.summary.sections {
        say(&s.title.text);
        say(&s.body.text);
    }
    for zone in &bp.contracts.work.zones {
        say(&zone.name.text);
        zone.owns_paths.iter().for_each(|p| say(&of_path(p)));
    }
    for m in &bp.contracts.work.milestones {
        say(&m.goal.text);
    }
    let found = usable(conn)?;
    Ok(names(&best(found.iter(), &words, MAX_DESIGN_SKILLS)))
}

/// Say in the plan which skills each card will get.
pub(crate) fn of_plan(
    conn: &Connection,
    bp: &Blueprint,
    specs: &[CardSpec],
    plan: &mut PlanPreview,
) -> Result<(), StoreError> {
    let found = usable(conn)?;
    for (card, spec) in plan.cards.iter_mut().zip(specs) {
        card.skills = Some(names(&choose(&found, Some(bp), spec)));
    }
    Ok(())
}

fn names(skills: &[&Usable]) -> Vec<String> {
    skills.iter().map(|s| s.name.clone()).collect()
}

/// The text of the skills `card` gets for its next attempt, and which ones they are.
pub(crate) fn of_card(conn: &Connection, card: &Card) -> Result<(String, Vec<String>), StoreError> {
    let found = usable(conn)?;
    if found.is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let bp = gate::design(conn, &card.goal_id)?;
    Ok(render(&choose(&found, bp.as_ref(), &card.spec)))
}

/// Of the skills the design names (§27.7 `PlanCard.skills`), the ones that fit the card. A goal
/// without a design names none, and its cards choose from all.
fn choose<'a>(found: &'a [Usable], bp: Option<&Blueprint>, spec: &CardSpec) -> Vec<&'a Usable> {
    let mut words = bp.map(about).unwrap_or_default();
    words.extend(words_of(kind_str(spec.kind)));
    words.extend(words_of(&spec.title));
    words.extend(words_of(&spec.instructions));
    for path in spec.owns_paths.iter().chain(&spec.context_files) {
        words.extend(words_of(&of_path(path)));
    }
    let named = |s: &&Usable| bp.is_none_or(|bp| bp.applied_skills.contains(&s.name));
    best(found.iter().filter(named), &words, MAX_PROMPT_SKILLS)
}

fn best<'a>(
    found: impl Iterator<Item = &'a Usable>,
    words: &BTreeSet<String>,
    most: usize,
) -> Vec<&'a Usable> {
    let mut fits: Vec<(usize, &Usable)> = found
        .map(|s| (shared(s, words), s))
        .filter(|(n, _)| *n >= FIT)
        .collect();
    fits.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    fits.truncate(most);
    fits.into_iter().map(|(_, s)| s).collect()
}

fn shared(skill: &Usable, words: &BTreeSet<String>) -> usize {
    let mut own: BTreeSet<_> = words_of(&skill.name).collect();
    own.extend(words_of(skill.doc.description.as_deref().unwrap_or("")));
    own.iter()
        .filter(|a| words.iter().any(|b| same(a, b)))
        .count()
}

/// Korean writes its particles onto a word, so there the start of one is enough.
fn same(a: &str, b: &str) -> bool {
    a == b
        || !a.is_ascii()
            && !b.is_ascii()
            && a.chars().count().min(b.chars().count()) >= 2
            && (a.starts_with(b) || b.starts_with(a))
}

fn words_of(text: &str) -> impl Iterator<Item = String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(|word| {
            let word = word.to_lowercase();
            let one = word
                .strip_suffix('s')
                .filter(|w| word.is_ascii() && w.len() > 2 && !w.ends_with(['s', 'u', 'i']));
            one.map_or_else(|| word.clone(), str::to_owned)
        })
        .filter(|w| w.chars().count() > 1 && !COMMON.split_whitespace().any(|c| c == w))
        .collect::<Vec<_>>()
        .into_iter()
}

/// Skills are mostly described in English, a goal in the person's language: what its design is
/// has the words both use.
fn about(bp: &Blueprint) -> BTreeSet<String> {
    let form = match bp.form {
        ArtifactForm::WebApp => "web webapp website frontend page browser html css ui",
        ArtifactForm::Cli => "cli terminal command",
        ArtifactForm::Bot => "bot chat",
        ArtifactForm::Library => "library package api",
        ArtifactForm::MlPipeline => "ml model training dataset",
        ArtifactForm::DataAnalysis => "data analysis chart csv",
        ArtifactForm::Game => "game",
        _ => "",
    };
    let kind = match bp.playbook {
        PlaybookKind::Bugfix => "bug bugfix debug debugging",
        PlaybookKind::Gardening => "refactor refactoring cleanup",
        _ => bp.playbook.as_str(),
    };
    let stack = Stack::designed(bp);
    let known = format!("{form} {kind} {} {}", stack.language(), stack.title());
    words_of(&known).collect()
}

/// A path with the language of its file named.
fn of_path(path: &str) -> String {
    let language = match path.rsplit_once('.').map_or("", |(_, end)| end) {
        "py" => "python",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" => "javascript",
        "rs" => "rust",
        "sql" => "database",
        "md" => "markdown documentation",
        _ => "",
    };
    format!("{path} {language}")
}
