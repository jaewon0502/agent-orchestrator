//! What the worker and the judge are told the person asked for: the answers of screen 0 and
//! the confirmed design (§25), ahead of the goal's own words, and first of all the feedback that
//! was taken in since. The planner's cards are its reading of these; a requirement it leaves off
//! every card still reaches both this way.
//!
//! Nothing here comes from a worker, and nothing says which model wrote the design, so the
//! judge stays blind (§8.2). The text is bounded; whatever does not fit is named.

use orch_contract::{AnswerChoice, BasePolarity, Blueprint, Check, ProofStep, Question};
use orch_store::v4::FeedbackRow;
use orch_store::{Connection, read, v4};
use serde_json::Value;

use super::super::engine::Result;
use super::super::guards::of_design;
use crate::feedback;
use crate::model::{Card, CardKind};
use crate::phase0::blueprint::{load_blueprint, same_design};
use crate::phase0::drive;
use crate::phase0::proof::metric::{PRED_OUT, SEED};

/// The whole brief, in UTF-8 bytes. The worker's and the judge's goal blocks hold this much.
pub(crate) const BRIEF_MAX: usize = 24_000;
/// What long confirmed items leave at least for the goal's own words: the room they had
/// before there was anything to put ahead of them.
const WORDS_FLOOR: usize = 12_000;
/// One answer or one design line when not all fit whole, so that none crowds out the rest.
const ITEM_MAX: usize = 2_000;
/// Headings and cut notes.
const FRAME: usize = 300;

const LEAD: &str = "Confirmed requirements. Where they differ from the original request at the \
                    end, they win.";
const SINCE: &str = "Feedback the person gave while the work was under way, the newest first. Where \
                     they differ, the newer one wins, and each wins over everything below:";
const WORDS: &str = "Original request:";

/// `text` cut to `max` bytes, saying how much is gone.
fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max.saturating_sub(48);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let left = text[end..].chars().count();
    format!("{} [cut: {left} characters left out]", &text[..end])
}

/// One entry of a list. Its further lines are indented, so that no text in it reads as a
/// heading of the prompt around it.
fn item(label: &str, text: &str, max: usize) -> String {
    clip(
        &format!("- {label}: {}", text.trim().replace('\n', "\n  ")),
        max,
    )
}

/// The questions a person answered. One they left to the planner is not a decision of theirs.
fn answers(questions: &[Question], max: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for q in questions {
        let Some(answer) = &q.answer else { continue };
        let chosen = match answer.choice {
            AnswerChoice::Opt1 => Some(1),
            AnswerChoice::Opt2 => Some(2),
            AnswerChoice::Opt3 => Some(3),
            _ => None,
        }
        .and_then(|n| q.options.iter().find(|o| o.n == n))
        .map(|o| &o.text.text);
        if let Some(text) = answer.free_text.as_ref().map(|t| &t.text).or(chosen) {
            lines.push(item("Question", &q.prompt.text, max));
            lines.push(item("Answer", text, max));
        }
    }
    lines
}

fn shown(proof: &ProofStep, checks: &[Check]) -> Option<String> {
    let command = proof.command.as_ref()?;
    let mut expect = Vec::new();
    if let Some(code) = proof.expect.exit_code {
        expect.push(format!("exit code {code}"));
    }
    expect.extend(
        proof
            .expect
            .stdout_contains
            .iter()
            .map(|s| format!("output contains {s:?}")),
    );
    expect.extend(proof.expect.http.iter().map(|asked| {
        let holds = asked.body_contains.as_ref();
        let holds = holds.map_or_else(String::new, |text| format!(" and contains {text:?}"));
        let (method, path, status) = (&asked.method, &asked.path, asked.expect_status);
        format!("{method} {path} at the port in PORT gives {status}{holds}")
    }));
    expect.extend(checks.iter().filter_map(|c| match c {
        Check::MetricCheck(m) if Some(&m.check_id) == proof.expect.metric_check.as_ref() => {
            let better = if m.direction == "minimize" {
                "lower"
            } else {
                "higher"
            };
            Some(format!(
                "writes its predictions to the path in {PRED_OUT} and takes its random seed from \
                 {SEED}; the manager scores {}, {better} is better",
                m.metric_name
            ))
        }
        _ => None,
    }));
    let (id, command) = (&proof.proof_id, &command.display);
    Some(format!("{id}: {command} ({})", expect.join("; ")))
}

fn design(bp: &Blueprint, max: usize) -> Vec<String> {
    let mut lines = vec![item("Result", &bp.summary.headline.text, max)];
    lines.extend(
        bp.summary
            .sections
            .iter()
            .map(|s| item(&s.title.text, &s.body.text, max)),
    );
    for m in &bp.contracts.work.milestones {
        let name = m.milestone.as_str();
        lines.push(item(name, &m.goal.text, max));
        lines.extend(
            bp.contracts
                .verification
                .proofs
                .iter()
                .filter(|p| m.proofs.contains(&p.proof_id))
                .filter_map(|p| shown(p, &bp.contracts.verification.checks))
                .map(|text| item(&format!("{name} shows"), &text, max)),
        );
    }
    let mut commands: Vec<&str> = of_design(&bp.contracts.verification.checks)
        .map(|c| c.command.display.as_str())
        .collect();
    commands.dedup();
    if !commands.is_empty() {
        let text = format!(
            "{}. A comment or a setting that turns a rule off fails too. What was there before a \
             change, and what is in an acceptance test the card may not change, is not held \
             against it.",
            commands.join("; ")
        );
        lines.push(item("Checked before the tests with", &text, max));
    }
    lines
}

/// The design the person (or Auto) confirmed last; a newer one they have not confirmed does
/// not count yet.
pub(crate) fn confirmed(conn: &Connection, goal_id: &str) -> Result<Option<Blueprint>> {
    let Some(latest) = v4::latest_blueprint(conn, goal_id)? else {
        return Ok(None);
    };
    for version in (1..=latest.version).rev() {
        let loaded = load_blueprint(conn, goal_id, Some(version)).map_err(super::unreadable)?;
        if let Some(bp) = loaded.filter(|b| b.confirmed.is_some()) {
            return Ok(Some(bp));
        }
    }
    Ok(None)
}

/// How the tests of `card` go on the base tree (§27.8 rule 11), as the confirmed design says
/// for the role of the card's milestone. Without a design they must fail there.
pub(crate) fn on_base(conn: &Connection, card: &Card) -> Result<BasePolarity> {
    let writes_tests = matches!(card.spec.kind, CardKind::Test | CardKind::Chore);
    let Some(stage) = super::draft::milestone_of(&card.spec).filter(|_| writes_tests) else {
        return Ok(BasePolarity::MustFail);
    };
    if orch_store::user_version(conn)? < 4 {
        return Ok(BasePolarity::MustFail);
    }
    Ok(confirmed(conn, &card.goal_id)?
        .and_then(|bp| {
            let mut plans = bp.contracts.work.milestones.iter();
            let role = plans.find(|m| m.milestone == stage)?.role;
            bp.contracts.verification.red_on_base.get(&role).copied()
        })
        .unwrap_or(BasePolarity::MustFail))
}

/// Whether a person acted on this design: asked for a change it holds, or confirmed this
/// content. A version number says neither: the engine makes versions of its own.
fn a_person_acted(conn: &Connection, goal_id: &str, bp: &Blueprint) -> Result<bool> {
    if drive::revised_design(conn, goal_id)?.is_some_and(|shown| bp.version > shown) {
        return Ok(true);
    }
    for version in 1..=bp.version {
        let loaded = load_blueprint(conn, goal_id, Some(version)).map_err(super::unreadable)?;
        if loaded.is_some_and(|b| {
            let by_person = b.confirmed.as_ref().is_some_and(|c| c.by != "auto");
            by_person && same_design(&b, bp)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The heading of the confirmed design. After answers, one a person acted on replaces what it
/// differs from; otherwise it is only a model's reading of them.
fn heading(bp: &Blueprint, answered: bool, by_person: bool) -> String {
    if answered && by_person {
        format!(
            "Confirmed design, version {} (made after the answers above; where they differ, \
             this design wins):",
            bp.version
        )
    } else {
        format!("Confirmed design, version {}:", bp.version)
    }
}

/// The feedback, the answers and the confirmed design as list lines, each cut to `max` bytes.
fn confirmed_items(
    feedback: &[FeedbackRow],
    questions: Option<&[Question]>,
    bp: Option<(&Blueprint, bool)>,
    max: usize,
) -> Vec<String> {
    let mut items = Vec::new();
    if !feedback.is_empty() {
        items.push(SINCE.to_owned());
        items.extend(feedback.iter().map(|f| item("Feedback", &f.text, max)));
    }
    let mut any = false;
    match questions {
        Some(questions) => {
            let answered = answers(questions, max);
            any = !answered.is_empty();
            if any {
                items.push("Answers the person gave:".to_owned());
                items.extend(answered);
            }
        }
        None => items.push("- The person's answers could not be read.".to_owned()),
    }
    if let Some((bp, by_person)) = bp {
        items.push(heading(bp, any, by_person));
        items.extend(design(bp, max));
    }
    items
}

/// The feedback that counts for `card_id`, the newest first. A card that was past changing when
/// it was taken in still does what it was given: the change is the work of another card.
fn feedback_for(conn: &Connection, goal_id: &str, card_id: &str) -> Result<Vec<FeedbackRow>> {
    let mut rows = Vec::new();
    for f in feedback::applied(conn, goal_id)?.into_iter().rev() {
        let left = read::kv_get(conn, &feedback::left_key(&f.id))?;
        let left = left.as_ref().and_then(Value::as_array);
        if !left.is_some_and(|ids| ids.iter().any(|id| id == card_id)) {
            rows.push(f);
        }
    }
    Ok(rows)
}

/// The goal as the worker and the judge of `card_id` read it. A goal without screens 0 and 1,
/// such as one made from a card file, is its own words.
pub(crate) fn goal_brief(conn: &Connection, goal: &read::GoalRow, card_id: &str) -> Result<String> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(goal.prompt.clone());
    }
    let Some(row) = v4::get_phase0_session(conn, &goal.id)? else {
        return Ok(goal.prompt.clone());
    };
    let questions: std::result::Result<Vec<Question>, _> = row
        .questions
        .into_iter()
        .map(serde_json::from_value)
        .collect();
    let bp = match confirmed(conn, &goal.id)? {
        Some(bp) => {
            let by_person = a_person_acted(conn, &goal.id, &bp)?;
            Some((bp, by_person))
        }
        None => None,
    };
    let feedback = feedback_for(conn, &goal.id, card_id)?;
    let room = BRIEF_MAX - FRAME - goal.prompt.len().min(WORDS_FLOOR);
    let lines = |max| {
        let bp = bp.as_ref().map(|(bp, by_person)| (bp, *by_person));
        confirmed_items(&feedback, questions.as_deref().ok(), bp, max)
    };
    let mut items = lines(usize::MAX);
    if items.iter().map(|line| line.len() + 1).sum::<usize>() > room {
        items = lines(ITEM_MAX);
    }
    if items.is_empty() {
        return Ok(goal.prompt.clone());
    }
    let mut out = format!("{LEAD}\n");
    let (mut used, mut left_out) = (0, 0);
    for line in &items {
        // Once one does not fit, the later ones stay out too: the order is the priority.
        if left_out == 0 && used + line.len() < room {
            used += line.len() + 1;
            out.push_str(line);
            out.push('\n');
        } else {
            left_out += 1;
        }
    }
    if left_out > 0 {
        out.push_str(&format!(
            "[cut: {left_out} more lines of the confirmed items did not fit this prompt]\n"
        ));
    }
    let words = clip(
        &goal.prompt,
        BRIEF_MAX.saturating_sub(out.len() + WORDS.len() + 2),
    );
    out.push_str(&format!("{WORDS}\n{words}"));
    Ok(out)
}
