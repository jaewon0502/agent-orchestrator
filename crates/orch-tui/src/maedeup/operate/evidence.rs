//! A proof and the changes in full (DESIGN.md §25.5, §25.6). The first preview, a failed proof and
//! the briefing open these over themselves.
use super::{
    T,
    draw::{block, labelled},
    page::{Focus, Lines, Look, Step, View},
};
use crate::{
    link::history,
    maedeup::{
        mapping::{notice, plain},
        theme::*,
    },
};
use orch_contract::{
    CardKind, DiffFile, DiffView, DisplayText, Locale, MetricValue, ProofArtifact, ProofBundle,
    ProofKind,
};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::json;

const PROOF: &str = "proof:";
/// How many lines of its output a proof that did not pass shows in the list.
const WHY: usize = 4;
pub const DIFF: &str = "diff";
const DIFF_FILE: &str = "diff:";
const CARD_DIFF: &str = "card-diff:";

#[derive(Clone, Copy)]
pub enum Page<'a> {
    /// The full text of one proof.
    Proof(&'a str),
    /// The changes of the goal or of one of its cards, or those of one file.
    Diff(Option<&'a str>, Option<&'a str>),
}

/// The page with the changes of one card, or those of one file.
pub fn diff_of(card: Option<&str>, path: Option<&str>) -> String {
    match (card, path) {
        (Some(card), Some(path)) => format!("{CARD_DIFF}{card}:{path}"),
        (Some(card), None) => format!("{CARD_DIFF}{card}"),
        (None, Some(path)) => format!("{DIFF_FILE}{path}"),
        (None, None) => DIFF.into(),
    }
}

pub fn opened<'a>(v: &View<'a>) -> Option<Page<'a>> {
    let id = v.open?;
    if id == DIFF {
        return Some(Page::Diff(None, None));
    }
    if let Some(of) = id.strip_prefix(CARD_DIFF) {
        let (card, path) = of
            .split_once(':')
            .map_or((of, None), |(card, path)| (card, Some(path)));
        return Some(Page::Diff(Some(card), path));
    }
    let file = || {
        id.strip_prefix(DIFF_FILE)
            .map(|path| Page::Diff(None, Some(path)))
    };
    id.strip_prefix(PROOF).map(Page::Proof).or_else(file)
}

pub fn look(v: &View, page: Page) -> Look {
    match page {
        Page::Proof(id) => Look::Query("proof_text", json!({ "artifact_id": id })),
        Page::Diff(card, path) => {
            let mut args = match card {
                Some(card) => json!({ "card_id": card }),
                None => json!({ "goal_id": v.goal.goal_id }),
            };
            if let Some(path) = path {
                args["path"] = json!(path);
            }
            Look::Query("diff", args)
        }
    }
}

/// The changes the open page asked for.
fn diff(v: &View, path: Option<&str>) -> Option<DiffView> {
    history::decode_diff(v.json()?, path)
}

/// The full text of the open proof.
fn proof_text(v: &View) -> Option<DisplayText> {
    serde_json::from_value(v.json()?.clone()).ok()
}

pub fn rows(v: &View, page: Page) -> usize {
    match page {
        Page::Diff(_, None) => diff(v, None).map_or(0, |d| d.files.len()),
        _ => 0,
    }
}

pub fn row_name(v: &View, page: Page, at: usize) -> Option<String> {
    match page {
        Page::Diff(_, None) => diff(v, None)?.files.get(at).map(|f| f.path.clone()),
        _ => None,
    }
}

pub fn keys(page: Page) -> T {
    match page {
        Page::Diff(_, None) => T::KeysDiff,
        _ => T::KeysFullText,
    }
}

pub fn key(v: &View, page: Page, code: KeyCode) -> Step {
    let unusable = v.found.is_some()
        && match page {
            Page::Proof(_) => proof_text(v).is_none(),
            Page::Diff(_, path) => diff(v, path).is_none(),
        };
    match (page, code) {
        (_, KeyCode::Char('r')) if v.failed || unusable => Step::Reload,
        // It acts on the selected file, which the person may have scrolled past.
        (Page::Diff(_, None), KeyCode::Enter) if !v.row_shown => Step::ShowRow,
        (Page::Diff(card, None), KeyCode::Enter) => {
            match diff(v, None).and_then(|d| d.files.into_iter().nth(v.row)) {
                Some(file) => Step::Open(diff_of(card, Some(&file.path))),
                None => Step::Nothing,
            }
        }
        _ => Step::Nothing,
    }
}

fn readable(kind: ProofKind) -> bool {
    matches!(
        kind,
        ProofKind::StateChart
            | ProofKind::CliTranscript
            | ProofKind::HttpCheck
            | ProofKind::DomCheck
    )
}

/// Open the picture or the full text of one proof of the shown bundle.
pub fn open(bundle: &ProofBundle, row: usize) -> Step {
    match bundle.artifacts.get(row) {
        // The engine names the file. The page has only the proof's id (§31 I5).
        Some(a) if a.kind == ProofKind::Screenshot && a.file.is_some() => {
            Step::Picture(Box::new(bundle.clone()), a.artifact_id.clone())
        }
        Some(a) if readable(a.kind) => Step::Open(format!("{PROOF}{}", a.artifact_id)),
        Some(_) => Step::Tell(T::NoFullText),
        None => Step::Nothing,
    }
}

/// What stands in the place of an answer that did not come, or that shows nothing.
pub fn pending(v: &View, failed: T) -> Line<'static> {
    let (text, color) = if v.failed || v.found.is_some() {
        (failed, RED)
    } else {
        (T::BriefLoading, GOLD)
    };
    Line::from(span(text.text(v.locale), color))
}

pub fn draw(v: &View, page: Page, out: &mut Lines) -> Focus {
    let l = v.locale;
    let title = match page {
        Page::Proof(_) => T::FullText,
        Page::Diff(..) => T::DiffTitle,
    };
    out.push(Line::from(span(title.text(l), GEMINI)));
    match page {
        Page::Proof(_) => {
            match proof_text(v) {
                Some(text) => block(l, &text, out),
                None => out.push(pending(v, T::TextFailed)),
            }
            None
        }
        Page::Diff(_, path) => {
            let Some(d) = diff(v, path) else {
                out.push(pending(v, T::DiffFailed));
                return None;
            };
            changes(l, &d, v.row, path.is_some(), out)
        }
    }
}

/// The kinds of the cards that changed the file, as far as the engine names them.
fn made_by(l: Locale, file: &DiffFile) -> String {
    let kinds = file.card_kinds.iter().flatten();
    let names = kinds.filter_map(|kind| {
        Some(match kind {
            CardKind::Test => T::ChangeTest,
            CardKind::Chore => T::ChangeChore,
            CardKind::Build => T::ChangeBuild,
            CardKind::Plan => T::ChangePlan,
            _ => return None,
        })
    });
    names.map(|name| format!(" · {}", name.text(l))).collect()
}

/// The files, and the text of the selected one. All of them at once would hide the list.
fn changes(l: Locale, d: &DiffView, row: usize, single: bool, out: &mut Lines) -> Focus {
    let sum = |of: fn(&DiffFile) -> i64| d.files.iter().map(of).sum::<i64>();
    out.push(Line::from(span(
        format!(
            "  {} → {} · {} {} · +{} −{}",
            plain(&d.base_short),
            plain(&d.head_short),
            T::DiffFiles.text(l),
            d.files.len(),
            sum(|f| f.added),
            sum(|f| f.removed)
        ),
        MUTED,
    )));
    if d.truncated {
        out.push(Line::from(span(format!("  {}", T::DiffCut.text(l)), GOLD)));
    }
    if d.files.is_empty() {
        out.push(Line::from(span(
            format!("  {}", T::DiffEmpty.text(l)),
            TEXT,
        )));
    }
    let mut focus = None;
    for (i, file) in d.files.iter().enumerate() {
        let selected = i == row;
        let start = out.len();
        out.push(Line::from(span(
            format!(
                "{} {} · {}{} · +{} −{}",
                if selected { "▸" } else { " " },
                plain(&file.path),
                plain(&file.status),
                made_by(l, file),
                file.added,
                file.removed
            ),
            if selected { WHITE } else { TEXT },
        )));
        if !selected {
            continue;
        }
        focus = Some((start, out.len()));
        if file.hunks.text.is_empty() {
            let why = if file.truncated {
                T::DiffCut
            } else {
                T::DiffNoText
            };
            out.push(Line::from(span(format!("  {}", why.text(l)), GOLD)));
        } else {
            block(l, &file.hunks, out);
        }
    }
    // One file has no other row to select, so its text scrolls freely.
    focus.filter(|_| !single)
}

pub fn artifact(l: Locale, a: &ProofArtifact, selected: bool, out: &mut Lines) {
    // A flaky or unrun proof is not a pass, whatever else it says (§25.6).
    let (mark, state, color) = match a.status.as_str() {
        _ if a.flaky => ("⚠", T::ProofFlaky, GOLD),
        "pass" => ("✓", T::ProofPass, GEMINI),
        "fail" => ("✗", T::ProofFail, RED),
        "skipped" => ("–", T::ProofNotRun, GOLD),
        _ => ("?", T::ProofUnverified, GOLD),
    };
    let point = if selected { "▸" } else { " " };
    let mut state = state.text(l).to_owned();
    if a.required {
        state.push_str(" · ");
        state.push_str(T::ProofRequired.text(l));
    }
    out.push(Line::from(vec![
        span(format!("{point} {mark} "), color),
        span(notice(l, &a.title), if selected { WHITE } else { TEXT }),
        span(format!("  · {state}"), color),
    ]));
    let (mut how, sha) = (notice(l, &a.how), plain(&a.sha));
    if !how.contains(&sha) {
        how = format!("{how} · {sha}");
    }
    out.push(Line::from(span(format!("     {how}"), MUTED)));
    if let Some(m) = &a.metric {
        metric(l, m, out);
    }
    if let Some(excerpt) = &a.excerpt {
        let said: Vec<&str> = excerpt.text.lines().collect();
        let passed = a.status == "pass" && !a.flaky;
        // A pass needs one line. What went wrong stands in the last lines (§25.6).
        let lines = if passed {
            &said[..said.len().min(1)]
        } else {
            &said[said.len().saturating_sub(WHY)..]
        };
        let shown = DisplayText {
            text: lines.first().copied().unwrap_or_default().to_owned(),
            truncated: passed && (excerpt.truncated || said.len() > 1),
            ..excerpt.clone()
        };
        out.push(Line::from(span(
            format!("     {}", labelled(l, &shown)),
            TEXT,
        )));
        for line in lines.iter().skip(1) {
            out.push(Line::from(span(format!("     {}", plain(line)), TEXT)));
        }
    }
}

fn metric(l: Locale, m: &MetricValue, out: &mut Lines) {
    let mut text = format!("     {} {}", plain(&m.name), m.value);
    if let Some(baseline) = m.baseline {
        // The contract does not say which direction is better, so this is no "improved".
        let beyond = (m.value - baseline).abs() > m.noise_band;
        let verdict = if beyond {
            T::BeyondNoise
        } else {
            T::WithinNoise
        };
        text.push_str(&format!(
            " · {} {baseline} · {}",
            T::Baseline.text(l),
            verdict.text(l)
        ));
    }
    text.push_str(&format!(
        " · {} ±{} · {}",
        T::NoiseBand.text(l),
        m.noise_band,
        plain(&m.fold)
    ));
    out.push(Line::from(span(text, TEXT)));
}
