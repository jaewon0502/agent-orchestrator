//! What the planning calls answer, and what the engine makes of it (DESIGN.md §25.1, §25.2,
//! §25.4). The model writes small drafts: words, paths, test names and proof commands. Every
//! contract value a check relies on (roles, check commands, landing, limits, ids) is filled in
//! here, so a draft cannot weaken one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use orch_contract::{
    ApprovalMode, ArtifactForm, Blueprint, CardKind, Check, CheckScope, CommandSpec,
    CommonContracts, DisplayText, EnvConfig, EnvPolicy, EnvVar, EstimateTier, EtaEstimate,
    FeatureArea, FeatureMapChecks, FieldOrigin, FoldPlan, FreeDesign, FreeSection, GpuNeed,
    GpuPolicy, HttpProbe, Improvement, JUnitCheck, JunitExpect, LandingPlan, LimitPlan,
    LimitSafety, MessageKey, MessageRef, MetricCheck, MetricScoring, Milestone, MilestonePlan,
    MockBoundary, NetworkNeed, NetworkPolicy, PackageChange, PackageSpec, PlanCard, PlanPreview,
    PlaybookKind, ProofExpect, ProofKind, ProofPath, ProofStep, Question, QuestionOption,
    QuestionTopic, Scalar, SkeletonEntry, SkeletonKind, SmokeCliCheck, TextOrigin, Toolchain,
    VerificationSpec, Violation, WorkPlan, WorkZone,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cards::{Code, IntakeError, Why, norm_glob, parse_cards};
use crate::clean::clean_text;
use crate::criteria::{DoneCriterion, Expect};
use crate::diff::valid_relative_path;
use crate::guardrails::{self, Configured};
use crate::hold_actions::MAX_HINT_CHARS;
use crate::intake::{IntakeResult, Note};
use crate::loopback::{valid_mock, valid_route};
use crate::manager::chosen::difficulty;
use crate::manager::codec::criterion_value;
use crate::manager::worker_status::{MissingDependency, versions};
use crate::model::CardSpec;
use crate::phase0::blueprint::{LandingChoice, lands_alone};
use crate::phase0::proof::PROBES_MAX;
use crate::phase0::proof::metric::{self, Datasets};
use crate::policy::schema::Guardrails;
use crate::stacks::{FULL_CHECK, Stack};
use crate::{pasted, playbooks, protected};

/// The check ids the engine gives every blueprint it assembles.
const SEED_CHECK: &str = "test_tool";
/// Longest text a draft may put into one field shown on a screen.
const TEXT_MAX: usize = 4_000;
const PROOF_TIMEOUT_S: u64 = 60;
/// Go and Rust build the program first.
const PROOF_BUILD_TIMEOUT_S: u64 = 300;
/// How often a metric is taken, each time with another seed (§8.7).
const METRIC_SEEDS: i64 = 3;
/// A gain counts beyond this many standard deviations of the seeds.
const METRIC_NOISE: f64 = 2.0;
const METRIC_NAME_MAX: usize = 60;

/// A draft that is not the asked JSON, or says something the contract cannot hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Malformed(pub &'static str);

fn read<T: DeserializeOwned>(text: &str) -> Result<T, Malformed> {
    serde_json::from_str(text).map_err(|_| Malformed("not the asked JSON"))
}

fn shown(text: &str, origin: TextOrigin) -> Result<DisplayText, Malformed> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > TEXT_MAX {
        return Err(Malformed("a text is empty or too long"));
    }
    Ok(DisplayText::new(crate::redact::redact(text), origin))
}

fn object(properties: Value) -> Value {
    let required: Vec<_> = properties
        .as_object()
        .into_iter()
        .flat_map(|o| o.keys().cloned())
        .collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn list(items: Value) -> Value {
    json!({"type": "array", "items": items})
}

fn text() -> Value {
    json!({"type": "string"})
}

fn choice(values: &[&str]) -> Value {
    json!({"type": "string", "enum": values})
}

fn optional(mut schema: Value) -> Value {
    let kind = schema["type"].take();
    schema["type"] = json!([kind, "null"]);
    schema
}

// ------------------------------------------------------------------------------- questions

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionsDraft {
    questions: Vec<QuestionDraft>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionDraft {
    topic: QuestionTopic,
    prompt: String,
    options: Vec<String>,
}

pub(super) fn questions_schema() -> String {
    let topics: Vec<_> = QuestionTopic::ALL.iter().map(|t| t.as_str()).collect();
    object(json!({
        "questions": list(object(json!({
            "topic": choice(&topics),
            "prompt": text(),
            "options": list(text()),
        }))),
    }))
    .to_string()
}

/// How many questions screen 0 may ask (§25.1): three, or one when nobody reviews the design.
pub(super) fn question_limit(mode: ApprovalMode) -> usize {
    if mode == ApprovalMode::Auto { 1 } else { 3 }
}

/// Each question has exactly three options and the first is the recommended one.
pub(super) fn questions(answer: &str, limit: usize) -> Result<Vec<Question>, Malformed> {
    let draft: QuestionsDraft = read(answer)?;
    draft
        .questions
        .iter()
        .take(limit)
        .enumerate()
        .map(|(i, q)| {
            if q.options.len() != 3 {
                return Err(Malformed("a question needs exactly three options"));
            }
            Ok(Question {
                question_id: format!("q{}", i + 1),
                topic: q.topic,
                prompt: shown(&q.prompt, TextOrigin::Model)?,
                options: q
                    .options
                    .iter()
                    .zip(1..)
                    .map(|(option, n)| {
                        Ok(QuestionOption {
                            n,
                            text: shown(option, TextOrigin::Model)?,
                            recommended: n == 1,
                        })
                    })
                    .collect::<Result<_, _>>()?,
                answer: None,
            })
        })
        .collect()
}

// ----------------------------------------------------------------------- the cause of a hold

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CauseDraft {
    summary: String,
    suggested_hint: String,
}

pub(super) fn cause_schema() -> String {
    object(json!({"summary": text(), "suggested_hint": text()})).to_string()
}

/// What the model takes for the cause, and the hint it suggests. A hint that is too long to
/// send is no answer.
pub(super) fn cause(answer: &str) -> Result<(DisplayText, DisplayText), Malformed> {
    let draft: CauseDraft = read(answer)?;
    if draft.suggested_hint.chars().count() > MAX_HINT_CHARS {
        return Err(Malformed("the hint is too long"));
    }
    let shown = |text: &str| shown(text, TextOrigin::Model);
    Ok((shown(&draft.summary)?, shown(&draft.suggested_hint)?))
}

// ------------------------------------------------------------------------------- blueprint

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlueprintDraft {
    /// Asked for only when there is a choice.
    #[serde(default)]
    runner: Option<String>,
    form: ArtifactForm,
    headline: String,
    sections: Vec<SectionDraft>,
    zones: Vec<ZoneDraft>,
    skeleton: Vec<SkeletonDraft>,
    milestones: Vec<MilestoneDraft>,
    #[serde(default)]
    outside: Vec<OutsideDraft>,
    #[serde(default)]
    packages: Vec<PackageDraft>,
    /// From the outside in: no inner one imports an outer one.
    #[serde(default)]
    layers: Vec<String>,
}

/// A package of the public registry of the design's language.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageDraft {
    name: String,
    versions: Option<String>,
}

/// A service the product calls that is not part of it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutsideDraft {
    name: String,
    variable: String,
    answers: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SectionDraft {
    title: String,
    body: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ZoneDraft {
    id: String,
    name: String,
    paths: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkeletonDraft {
    path: String,
    kind: SkeletonKind,
    purpose: String,
    /// Which of `layers` the code in it belongs to.
    #[serde(default)]
    layer: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MilestoneDraft {
    milestone: Milestone,
    goal: String,
    proofs: Vec<ProofDraft>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofDraft {
    path: ProofPath,
    argv: Vec<String>,
    stdin: Option<String>,
    exit_code: i64,
    stdout_contains: Vec<String>,
    /// What to ask of a program that serves HTTP; without it the program runs and ends.
    #[serde(default)]
    http: Option<Vec<RequestDraft>>,
    /// The number its predictions are scored by. Asked for only when there is a script.
    #[serde(default)]
    metric: Option<MetricDraft>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricDraft {
    name: String,
    direction: String,
    scorer: String,
    holdout: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestDraft {
    path: String,
    status: i64,
    contains: Option<String>,
}

/// `stacks` are the test runners the design may choose from.
pub(super) fn blueprint_schema(stacks: &[Stack], datasets: &Datasets) -> String {
    let names = |all: &[&'static str]| choice(all);
    let forms: Vec<_> = ArtifactForm::ALL.iter().map(|f| f.as_str()).collect();
    let kinds: Vec<_> = SkeletonKind::ALL.iter().map(|k| k.as_str()).collect();
    let stages: Vec<_> = Milestone::ALL.iter().map(|m| m.as_str()).collect();
    let paths: Vec<_> = ProofPath::ALL.iter().map(|p| p.as_str()).collect();
    let mut draft = json!({
        "form": names(&forms),
        "headline": text(),
        "sections": list(object(json!({"title": text(), "body": text()}))),
        "zones": list(object(json!({"id": text(), "name": text(), "paths": list(text())}))),
        "skeleton": list(object(json!({
            "path": text(), "kind": names(&kinds), "purpose": text(), "layer": optional(text()),
        }))),
        "layers": list(text()),
        "milestones": list(object(json!({
            "milestone": names(&stages),
            "goal": text(),
            "proofs": list(object(json!({
                "path": names(&paths),
                "argv": list(text()),
                "stdin": optional(text()),
                "exit_code": {"type": "integer"},
                "stdout_contains": list(text()),
                "http": optional(list(object(json!({
                    "path": text(),
                    "status": {"type": "integer"},
                    "contains": optional(text()),
                })))),
            }))),
        }))),
        "outside": list(object(json!({
            "name": text(), "variable": text(), "answers": text(),
        }))),
        "packages": list(object(json!({"name": text(), "versions": optional(text())}))),
    });
    if stacks.len() > 1 {
        let runners: Vec<_> = stacks.iter().map(|s| s.runner()).collect();
        draft["runner"] = names(&runners);
    }
    if datasets.complete() {
        let known = |all: &[String]| choice(&all.iter().map(String::as_str).collect::<Vec<_>>());
        let metric = optional(object(json!({
            "name": text(),
            "direction": names(&["maximize", "minimize"]),
            "scorer": known(&datasets.scorers),
            "holdout": known(&datasets.holdouts),
        })));
        let proof = &mut draft["milestones"]["items"]["properties"]["proofs"]["items"];
        proof["properties"]["metric"] = metric;
        if let Some(required) = proof["required"].as_array_mut() {
            required.push(json!("metric"));
        }
    }
    object(draft).to_string()
}

/// What the engine already knows when it assembles a blueprint.
pub(super) struct Base<'a> {
    pub goal_id: &'a str,
    pub version: i64,
    pub approval_mode: ApprovalMode,
    pub playbook: PlaybookKind,
    pub playbook_reason: MessageRef,
    pub playbook_auto: bool,
    /// The interpreter the manager runs checks with.
    pub python: &'a Path,
    pub landing: LandingChoice,
    pub limits: LimitPlan,
    /// Files of the person's folder that hold secrets and are not in its first commit.
    pub left_out: Vec<String>,
    /// The test runners to choose from, the usual one first. Never empty.
    pub stacks: Vec<Stack>,
    /// What a metric can be scored with. Empty for a playbook without one.
    pub datasets: Datasets,
    /// How strong the guardrails of a new project are.
    pub strength: Guardrails,
    /// The tools an existing repository has set up; `None` for a new project.
    pub configured: Option<Vec<Configured>>,
    pub now: f64,
}

/// The blueprint of one draft. Its violations are left to `save_blueprint`, which shows them
/// on screen 1.
pub(super) fn blueprint(answer: &str, base: &Base<'_>) -> Result<Blueprint, Malformed> {
    assemble(&read(answer)?, base, TextOrigin::Model)
}

fn assemble(
    draft: &BlueprintDraft,
    base: &Base<'_>,
    origin: TextOrigin,
) -> Result<Blueprint, Malformed> {
    let shown = |text: &str| shown(text, origin);
    let stack = match &draft.runner {
        Some(name) => Stack::of(name).filter(|s| base.stacks.contains(s)),
        None => base.stacks.first().copied(),
    }
    .ok_or(Malformed("the test runner is none of the choices"))?;
    let python = base
        .python
        .to_str()
        .ok_or(Malformed("the interpreter path is not UTF-8"))?;
    let template = playbooks::template(base.playbook).ok_or(Malformed("unknown playbook"))?;
    if draft.zones.is_empty() {
        return Err(Malformed("a blueprint needs a work zone"));
    }
    let zones = draft
        .zones
        .iter()
        .map(|z| {
            if z.paths.is_empty()
                || z.paths
                    .iter()
                    .any(|p| crate::cards::path_problem(p).is_some())
            {
                return Err(Malformed("a zone path is not a repository path"));
            }
            Ok(WorkZone {
                zone_id: z.id.clone(),
                name: shown(&z.name)?,
                owns_paths: z.paths.clone(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let skeleton = draft
        .skeleton
        .iter()
        .map(|s| {
            let path = s.path.trim_end_matches('/');
            // Test settings and rule files are the engine's, not a stub's.
            if !valid_relative_path(path)
                || protected::matches_any(path, protected::TEST_CONFIG_GLOBS, true)
            {
                return Err(Malformed("a skeleton path is not a repository path"));
            }
            Ok(SkeletonEntry {
                path: path.to_owned(),
                kind: s.kind,
                purpose: shown(&s.purpose)?,
                layer: s.layer.clone(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut proofs = Vec::new();
    let mut metrics = Vec::new();
    let mut milestones = Vec::new();
    for stage in Milestone::ALL {
        let mut found = draft.milestones.iter().filter(|m| m.milestone == stage);
        let (Some(m), None) = (found.next(), found.next()) else {
            return Err(Malformed("each milestone is written exactly once"));
        };
        let mut ids = Vec::new();
        for (p, n) in m.proofs.iter().zip(1..) {
            let kind = match &p.metric {
                Some(_) => "metric",
                None if serves(p) => "http",
                None => "cli",
            };
            let id = format!("{}-{kind}-{n}", stage.as_str().to_ascii_lowercase());
            let step = proof(p, &id, stack, python)?;
            proofs.push(match &p.metric {
                Some(asked) => scored(asked, step, &mut metrics, &base.datasets)?,
                None => step,
            });
            ids.push(id);
        }
        milestones.push(MilestonePlan {
            milestone: stage,
            role: template
                .role(stage)
                .ok_or(Malformed("unknown milestone role"))?,
            goal: shown(&m.goal)?,
            done_when: vec![FULL_CHECK.to_owned()],
            proofs: ids,
            hillclimb: None,
        });
    }

    let written = if origin == TextOrigin::Human {
        FieldOrigin::Human
    } else {
        FieldOrigin::AiDecided
    };

    let mocks = draft
        .outside
        .iter()
        .map(|service| {
            let mock = MockBoundary {
                name: crate::redact::redact(&service.name),
                base_url_env: service.variable.clone(),
                fixture_dir: service.answers.trim_end_matches('/').to_owned(),
            };
            if mock.name.trim().is_empty() || !valid_mock(&mock) {
                return Err(Malformed(
                    "an outside service needs a name, a variable that ends in _URL and a folder",
                ));
            }
            Ok(mock)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let packages = draft
        .packages
        .iter()
        .map(|p| {
            let spec = PackageSpec {
                ecosystem: stack.ecosystem(),
                name: p.name.clone(),
                version_spec: versions(p.versions.clone()),
                source: FROM_DESIGN.to_owned(),
                approved_by: "blueprint_confirm".to_owned(),
                request_id: None,
            };
            if !added(&spec).valid() {
                return Err(Malformed(
                    "a package is a name and versions of the registry",
                ));
            }
            Ok(spec)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let origins = [
        ("form", written),
        ("contracts.work.zones", written),
        ("contracts.work.landing.target", FieldOrigin::AiAuto),
        ("contracts.verification.checks", FieldOrigin::AiAuto),
    ];
    let mut field_origins: BTreeMap<_, _> = origins
        .into_iter()
        .map(|(field, origin)| (field.to_owned(), origin))
        .collect();
    if base.playbook_auto {
        field_origins.insert("playbook".to_owned(), FieldOrigin::AiAuto);
    }
    if !packages.is_empty() {
        let field = "contracts.environment.packages".to_owned();
        field_origins.insert(field, written);
    }
    let mut summary = FreeDesign {
        headline: shown(&draft.headline)?,
        sections: draft
            .sections
            .iter()
            .map(|s| {
                Ok(FreeSection {
                    title: shown(&s.title)?,
                    body: shown(&s.body)?,
                })
            })
            .collect::<Result<_, _>>()?,
    };
    own_sections(&mut summary, &base.left_out, stack);
    let (layers, rules) = match &base.configured {
        Some(found) => (Vec::new(), guardrails::detected(found, stack)),
        None => {
            let layers = match stack {
                Stack::Pytest => guardrails::layers(&draft.layers, &skeleton),
                _ => Vec::new(),
            };
            let rules = guardrails::seeded(stack, base.strength, !layers.is_empty());
            (layers, rules)
        }
    };
    if !rules.is_empty() {
        field_origins.insert("guardrails".to_owned(), FieldOrigin::AiAuto);
    }
    let mut design = Blueprint {
        goal_id: base.goal_id.to_owned(),
        version: base.version,
        hash: String::new(),
        form: draft.form,
        form_label: None,
        summary,
        contracts: CommonContracts {
            verification: verification(&zones, proofs, metrics, template, stack, python),
            environment: environment(base, stack, packages, mocks),
            work: WorkPlan {
                zones,
                milestones,
                landing: LandingPlan {
                    target: base.landing.target,
                    branch: format!("orch/{}", base.goal_id),
                    remote: base.landing.remote.clone(),
                    auto_apply: lands_alone(
                        base.approval_mode == ApprovalMode::Auto,
                        base.landing.target,
                    ),
                    available: base.landing.available.clone(),
                    remote_public: base.landing.remote_public,
                },
                limits: base.limits.clone(),
            },
        },
        skeleton,
        approval_mode: base.approval_mode,
        playbook: base.playbook,
        playbook_reason: base.playbook_reason.clone(),
        playbook_auto: base.playbook_auto,
        arena: None,
        guardrails: Vec::new(),
        layers,
        states: Vec::new(),
        transitions: Vec::new(),
        origin,
        made_by: None,
        created_at: base.now,
        confirmed: None,
        violations: Vec::new(),
        field_origins,
        // `save_blueprint` derives the estimate that is shown.
        eta: eta("blueprint", None),
        applied_skills: Vec::new(),
        requirements: None,
        follows_goal: None,
        one_way: None,
    };
    guardrails::set(&mut design, rules);
    Ok(design)
}

/// The command of the whole suite as a person types it.
fn suite_line(stack: Stack) -> String {
    match stack {
        Stack::Pytest => "python -m pytest".to_owned(),
        _ => stack.suite().join(" "),
    }
}

/// Longest list of left out files a design names.
const LEFT_OUT_MAX: usize = 20;

/// What the engine itself tells about every design, in words that need no language: a sentence
/// of the manager's own would need a message key.
///
/// The planner is asked to say in the person's words what language the result is in, since the
/// checks run nothing else. That section is there whether it did or not: that a design names a
/// language says nothing about what it builds. The files `git_init` left out are there as the
/// command that lists them in the person's folder, and its answer.
fn own_sections(design: &mut FreeDesign, left_out: &[String], stack: Stack) {
    let own = |title: &str, body: String| FreeSection {
        title: DisplayText::new(title, TextOrigin::Engine),
        body: DisplayText::new(body, TextOrigin::Engine),
    };
    let mut notices = vec![own(stack.title(), suite_line(stack))];
    if !left_out.is_empty() {
        let mut files = left_out[..left_out.len().min(LEFT_OUT_MAX)].join("\n");
        if left_out.len() > LEFT_OUT_MAX {
            files.push_str(&format!("\n+{}", left_out.len() - LEFT_OUT_MAX));
        }
        notices.push(own("git status --ignored", crate::redact::redact(&files)));
    }
    // A redraft may copy the ones before, also for another language.
    let languages = Stack::ALL.map(|known| own(known.title(), suite_line(known)));
    design.sections.retain(|s| {
        !languages
            .iter()
            .chain(&notices)
            .any(|n| s.title.text == n.title.text && s.body.text == n.body.text)
    });
    design.sections.extend(notices);
}

/// The design shown when no draft could be read: the goal's own words and one zone. A person
/// changes it or goes on with it (§25.2).
pub(super) fn plain_blueprint(goal: &str, base: &Base<'_>) -> Result<Blueprint, Malformed> {
    let line: String = goal
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("goal")
        .chars()
        .take(200)
        .collect();
    let stages: Vec<Value> = Milestone::ALL
        .iter()
        .map(|m| json!({"milestone": m.as_str(), "goal": line, "proofs": []}))
        .collect();
    let draft = json!({
        "form": ArtifactForm::Other.as_str(),
        "headline": line,
        "sections": [],
        "zones": [{"id": "app", "name": "app", "paths": ["src/**"]}],
        "skeleton": [],
        "milestones": stages,
    });
    let mut plain = blueprint(&draft.to_string(), base)?;
    plain.origin = TextOrigin::Engine;
    Ok(plain)
}

// ------------------------------------------------------------------------- a person's edit

/// The TOML that `v` of screen 1 opens (§25.2): what a draft may choose, in its shape. The
/// words are in the markdown beside it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DesignFile {
    form: ArtifactForm,
    #[serde(default)]
    layers: Vec<String>,
    #[serde(default)]
    skeleton: Vec<SkeletonDraft>,
    zones: Vec<ZoneDraft>,
    milestones: Vec<MilestoneDraft>,
    #[serde(default)]
    outside: Vec<OutsideDraft>,
    #[serde(default)]
    packages: Vec<PackageDraft>,
}

/// The design as the two files a person edits. [`edited`] reads them back.
pub(super) fn export(bp: &Blueprint) -> Result<(String, String), Malformed> {
    let VerificationSpec { checks, proofs, .. } = &bp.contracts.verification;
    let metric = |id: &String| {
        checks.iter().find_map(|c| match c {
            Check::MetricCheck(c) if c.check_id == *id => Some(MetricDraft {
                name: c.metric_name.clone(),
                direction: c.direction.clone(),
                scorer: c.scorer.scorer_id.clone(),
                holdout: c.holdout.dataset_id.clone(),
            }),
            _ => None,
        })
    };
    let request = |asked: &HttpProbe| RequestDraft {
        path: asked.path.clone(),
        status: asked.expect_status,
        contains: asked.body_contains.clone(),
    };
    let proof = |id: &String| {
        let step = proofs.iter().find(|p| p.proof_id == *id)?;
        let command = step.command.as_ref()?;
        let mut argv = command.argv.clone();
        // The manager put its own interpreter there.
        if let (Some(first), Some(python @ ("python" | "python3"))) =
            (argv.first_mut(), command.display.split(' ').next())
        {
            python.clone_into(first);
        }
        Some(ProofDraft {
            path: step.path,
            argv,
            stdin: step.stdin.clone(),
            exit_code: step.expect.exit_code.unwrap_or(0),
            stdout_contains: step.expect.stdout_contains.clone(),
            http: (!step.expect.http.is_empty())
                .then(|| step.expect.http.iter().map(request).collect()),
            metric: step.expect.metric_check.as_ref().and_then(metric),
        })
    };
    let environment = &bp.contracts.environment;
    let file = DesignFile {
        form: bp.form,
        skeleton: bp
            .skeleton
            .iter()
            .map(|s| SkeletonDraft {
                path: s.path.clone(),
                kind: s.kind,
                purpose: s.purpose.text.clone(),
                layer: s.layer.clone(),
            })
            .collect(),
        zones: (bp.contracts.work.zones.iter())
            .map(|z| ZoneDraft {
                id: z.zone_id.clone(),
                name: z.name.text.clone(),
                paths: z.owns_paths.clone(),
            })
            .collect(),
        milestones: (bp.contracts.work.milestones.iter())
            .map(|m| MilestoneDraft {
                milestone: m.milestone,
                goal: m.goal.text.clone(),
                proofs: m.proofs.iter().filter_map(proof).collect(),
            })
            .collect(),
        outside: (environment.external_api_mocks.iter())
            .map(|m| OutsideDraft {
                name: m.name.clone(),
                variable: m.base_url_env.clone(),
                answers: m.fixture_dir.clone(),
            })
            .collect(),
        packages: (environment.packages.iter())
            .filter(|p| p.source == FROM_DESIGN)
            .map(|p| PackageDraft {
                name: p.name.clone(),
                versions: p.version_spec.clone(),
            })
            .collect(),
        layers: bp.layers.clone(),
    };
    let toml = toml::to_string_pretty(&file).map_err(|_| Malformed("the design has no TOML"))?;
    let line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut markdown = format!("# {}\n", line(&bp.summary.headline.text));
    for s in &bp.summary.sections {
        markdown.push_str(&format!("\n## {}\n\n", line(&s.title.text)));
        let mut block = None;
        for l in s.body.text.lines() {
            if block.is_none() && looks_like_heading(l) {
                markdown.push('\\');
            }
            block = block_after(block, l);
            markdown.push_str(l);
            markdown.push('\n');
        }
        // An open block would take in the sections below it.
        if let Some((mark, length)) = block {
            markdown.extend(std::iter::repeat_n(mark, length));
            markdown.push('\n');
        }
    }
    Ok((toml, markdown))
}

/// The code block a line leaves open, by the mark that ends it and its length. The lines of a
/// block are text, whatever they look like.
fn block_after(block: Option<(char, usize)>, line: &str) -> Option<(char, usize)> {
    let line = line.trim();
    let Some(mark @ ('`' | '~')) = line.chars().next() else {
        return block;
    };
    let rest = line.trim_start_matches(mark);
    let length = line.len() - rest.len();
    match block {
        None if length >= 3 && !(mark == '`' && rest.contains('`')) => Some((mark, length)),
        Some((end, least)) if mark == end && length >= least && rest.is_empty() => None,
        _ => block,
    }
}

/// Whether a line of a section's own text would read as the headline or a section. Markdown
/// takes a `\` before it as "this is text", so a line that has one gets one more.
fn looks_like_heading(line: &str) -> bool {
    let line = line.trim_start_matches('\\');
    line.starts_with("# ") || line.starts_with("## ")
}

/// The headline and the sections of the markdown, or what is wrong and in which line.
fn words(markdown: &str) -> Result<(String, Vec<SectionDraft>), (Malformed, Option<usize>)> {
    let mut headline = None;
    let mut sections: Vec<SectionDraft> = Vec::new();
    let mut block = None;
    let mut block_at = 0;
    for (line, at) in markdown.lines().zip(1..) {
        let wrong = |why| Err((Malformed(why), Some(at)));
        let in_block = block.is_some();
        block = block_after(block, line);
        if !in_block {
            block_at = at;
        }
        if in_block && let Some(section) = sections.last_mut() {
            section.body.push_str(line);
            section.body.push('\n');
        } else if let Some(title) = line.strip_prefix("## ") {
            sections.push(SectionDraft {
                title: title.to_owned(),
                body: String::new(),
            });
        } else if let Some(title) = line.strip_prefix("# ") {
            if headline.replace(title.to_owned()).is_some() {
                return wrong("the markdown has two headlines");
            }
        } else if let Some(section) = sections.last_mut() {
            let escaped = line.strip_prefix('\\').filter(|l| looks_like_heading(l));
            section.body.push_str(escaped.unwrap_or(line));
            section.body.push('\n');
        } else if !line.trim().is_empty() {
            return wrong("the markdown has text outside a section");
        }
    }
    if block.is_some() {
        let why = Malformed("the markdown has a code block without an end");
        return Err((why, Some(block_at)));
    }
    let headline = headline.ok_or((Malformed("the markdown has no headline"), None))?;
    Ok((headline, sections))
}

/// The design of the two files a person edited, or what is wrong with them. An unknown key or
/// a wrong value is refused with its line (§25.2).
pub(super) fn edited(
    toml: &str,
    markdown: &str,
    base: &Base<'_>,
) -> Result<Blueprint, Vec<Violation>> {
    let refused = |place: String, code: &str| {
        vec![Violation {
            field_path: place,
            code: code.to_owned(),
            message: MessageRef {
                key: MessageKey::ViolationIntake,
                args: BTreeMap::from([("code".to_owned(), Scalar::Str(code.to_owned()))]),
                text_args: BTreeMap::new(),
            },
            reason: None,
        }]
    };
    let file: DesignFile = toml::from_str(toml).map_err(|e| {
        let at = e.span().map_or(0, |s| s.start.min(toml.len()));
        let line = toml.as_bytes()[..at]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1;
        refused(format!("toml:{line}"), &format!("toml_line_{line}"))
    })?;
    let slug = |why: Malformed| why.0.replace(' ', "_");
    let (headline, sections) = words(markdown).map_err(|(why, line)| match line {
        Some(line) => {
            let code = format!("{}_line_{line}", slug(why));
            refused(format!("markdown:{line}"), &code)
        }
        None => refused("markdown".to_owned(), &slug(why)),
    })?;
    let draft = BlueprintDraft {
        // The checks of the design stay those of its language: another one is another design.
        runner: None,
        form: file.form,
        headline,
        sections,
        zones: file.zones,
        skeleton: file.skeleton,
        milestones: file.milestones,
        outside: file.outside,
        packages: file.packages,
        layers: file.layers,
    };
    assemble(&draft, base, TextOrigin::Human).map_err(|why| refused("toml".to_owned(), &slug(why)))
}

/// Whether the command of a proof starts a server.
fn serves(draft: &ProofDraft) -> bool {
    draft.http.as_ref().is_some_and(|asked| !asked.is_empty())
}

/// A command the person can see the product work with. A Python project gets the manager's
/// interpreter, and both usual source layouts import, as in the seeded pytest settings.
fn proof(draft: &ProofDraft, id: &str, stack: Stack, python: &str) -> Result<ProofStep, Malformed> {
    let mut argv = draft.argv.clone();
    match argv.first().map(String::as_str) {
        None | Some("") => return Err(Malformed("a proof needs a command")),
        Some("python" | "python3") if stack == Stack::Pytest => python.clone_into(&mut argv[0]),
        Some(_) => {}
    }
    if draft.stdout_contains.iter().any(|s| s.is_empty()) {
        return Err(Malformed("an expected output is empty"));
    }
    let http = draft
        .http
        .iter()
        .flatten()
        .map(|asked| {
            if !valid_route(&asked.path) || !(100..600).contains(&asked.status) {
                return Err(Malformed(
                    "a request needs a path from / and an HTTP status",
                ));
            }
            Ok(HttpProbe {
                method: "GET".to_owned(),
                path: asked.path.clone(),
                expect_status: asked.status,
                body_contains: asked.contains.clone().filter(|text| !text.is_empty()),
                json_keys: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if http.len() > PROBES_MAX {
        return Err(Malformed("a proof asks too much of one server"));
    }
    let served = !http.is_empty();
    Ok(ProofStep {
        proof_id: id.to_owned(),
        kind: if served {
            ProofKind::HttpCheck
        } else {
            ProofKind::CliTranscript
        },
        path: draft.path,
        area: None,
        command: Some(CommandSpec {
            argv,
            cwd: ".".to_owned(),
            env: if stack == Stack::Pytest {
                vec![EnvVar {
                    name: "PYTHONPATH".to_owned(),
                    value: "src:.".to_owned(),
                }]
            } else {
                Vec::new()
            },
            timeout_s: match stack {
                Stack::Go | Stack::Cargo => PROOF_BUILD_TIMEOUT_S,
                _ => PROOF_TIMEOUT_S,
            },
            display: pasted::join(&draft.argv),
        }),
        route: http.first().map(|asked| asked.path.clone()),
        ui: Vec::new(),
        stdin: draft.stdin.clone().filter(|_| !served),
        transitions: Vec::new(),
        expect: ProofExpect {
            http,
            dom: Vec::new(),
            exit_code: (!served).then_some(draft.exit_code),
            stdout_contains: if served {
                Vec::new()
            } else {
                draft.stdout_contains.clone()
            },
            metric_check: None,
            limits: None,
        },
        required: true,
    })
}

/// The proof whose command writes predictions, with its check among `checks`: the milestones
/// that take the same score share one, and so its baseline.
fn scored(
    draft: &MetricDraft,
    mut step: ProofStep,
    checks: &mut Vec<MetricCheck>,
    datasets: &Datasets,
) -> Result<ProofStep, Malformed> {
    let name = crate::redact::redact(draft.name.trim());
    if name.is_empty()
        || name.chars().count() > METRIC_NAME_MAX
        || name.chars().any(char::is_control)
        || !matches!(draft.direction.as_str(), "maximize" | "minimize")
    {
        return Err(Malformed("a metric needs a short name and a direction"));
    }
    let (scorer, holdout) = datasets
        .pin(&draft.scorer, &draft.holdout)
        .ok_or(Malformed(
            "a metric needs a scoring script and a holdout of the lists",
        ))?;
    let mut predict = step
        .command
        .take()
        .filter(|_| step.kind == ProofKind::CliTranscript)
        .ok_or(Malformed("a metric needs a command that ends by itself"))?;
    predict.timeout_s = metric::TIMEOUT_S;
    let check = MetricCheck {
        check_id: format!("metric-{}", checks.len() + 1),
        predict: predict.clone(),
        scorer,
        holdout,
        metric_name: name,
        direction: draft.direction.clone(),
        baseline: None,
        improvement: Improvement {
            mode: "seed_std_k".to_owned(),
            k: METRIC_NOISE,
        },
        seeds: METRIC_SEEDS,
        folds: FoldPlan {
            select: vec![0, 1, 2, 3],
            confirm: vec![4],
        },
    };
    let same = |c: &&MetricCheck| {
        MetricCheck {
            check_id: c.check_id.clone(),
            ..check.clone()
        } == **c
    };
    let id = match checks.iter().find(same) {
        Some(known) => known.check_id.clone(),
        None => {
            let id = check.check_id.clone();
            checks.push(check);
            id
        }
    };
    step.kind = ProofKind::Metric;
    step.command = Some(predict);
    step.stdin = None;
    step.expect = ProofExpect {
        http: Vec::new(),
        dom: Vec::new(),
        exit_code: None,
        stdout_contains: Vec::new(),
        metric_check: Some(id),
        limits: None,
    };
    Ok(step)
}

/// The checks of every assembled blueprint: the test tool runs, and the whole test suite, with
/// the scores its proofs take. The commands follow from the runner, so there is nothing else
/// here for a draft to choose.
fn verification(
    zones: &[WorkZone],
    proofs: Vec<ProofStep>,
    metrics: Vec<MetricCheck>,
    template: &playbooks::Template,
    stack: Stack,
    python: &str,
) -> VerificationSpec {
    let owned = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    let (tool, display) = match stack {
        Stack::Pytest => (
            owned(&[python, "-m", "pytest", "--version"]),
            "pytest --version",
        ),
        Stack::Vitest | Stack::Jest => (owned(&["node", "--version"]), "node --version"),
        Stack::Go => (owned(&["go", "version"]), "go version"),
        Stack::Cargo => (owned(&["cargo", "--version"]), "cargo --version"),
    };
    let suite = match stack {
        Stack::Pytest => owned(&[python, "-m", "pytest"]),
        _ => owned(stack.suite()),
    };
    VerificationSpec {
        spec_version: 1,
        checks: [
            Check::SmokeCliCheck(SmokeCliCheck {
                check_id: SEED_CHECK.to_owned(),
                command: CommandSpec {
                    argv: tool,
                    cwd: ".".to_owned(),
                    env: Vec::new(),
                    timeout_s: 60,
                    display: display.to_owned(),
                },
                stdin: None,
                expect_exit: 0,
                stdout_contains: Vec::new(),
                stdout_json_keys: Vec::new(),
            }),
            Check::JUnitCheck(JUnitCheck {
                check_id: FULL_CHECK.to_owned(),
                runner: stack.runner().to_owned(),
                argv: suite,
                expect: JunitExpect {
                    tests_min: 1,
                    failed: 0,
                    skipped: 0,
                },
                scope: CheckScope::Full,
            }),
        ]
        .into_iter()
        .chain(metrics.into_iter().map(Check::MetricCheck))
        .collect(),
        seed_check: SEED_CHECK.to_owned(),
        full_test: vec![FULL_CHECK.to_owned()],
        m1_checks: vec![FULL_CHECK.to_owned()],
        network: NetworkNeed::None,
        gpu: GpuNeed::None,
        metric_scoring: MetricScoring::Local,
        proofs,
        red_on_base: template
            .roles
            .iter()
            .map(|r| (*r, playbooks::polarity(*r)))
            .collect(),
        feature_map_checks: FeatureMapChecks {
            areas: zones
                .iter()
                .map(|z| FeatureArea {
                    area: z.zone_id.clone(),
                    paths: z.owns_paths.clone(),
                })
                .collect(),
            format_blocking: true,
            stale_to_judge: true,
            max_bytes: 4096,
        },
        ratchet: None,
        hash: format!("engine-{}-1", stack.runner()),
    }
}

/// `PackageSpec.source` of a package the design brings in (§27.9).
pub(super) const FROM_DESIGN: &str = "blueprint";

/// A package of a design, as the change the package manager makes for it.
pub(super) fn added(package: &PackageSpec) -> MissingDependency {
    MissingDependency {
        ecosystem: package.ecosystem,
        name: package.name.clone(),
        version_spec: package.version_spec.clone(),
        change: PackageChange::Add,
        reason: String::new(),
    }
}

fn environment(
    base: &Base<'_>,
    stack: Stack,
    packages: Vec<PackageSpec>,
    mocks: Vec<MockBoundary>,
) -> EnvConfig {
    EnvConfig {
        env_id: format!("env-{}", base.goal_id),
        toolchains: vec![Toolchain {
            lang: stack.language().to_owned(),
            version: None,
            manager: "system".to_owned(),
        }],
        packages,
        local_env: None,
        metric_docker: None,
        env_policy: EnvPolicy {
            allow: Vec::new(),
            deny_patterns: Vec::new(),
            passthrough: Vec::new(),
        },
        network: NetworkPolicy {
            install_registries: Vec::new(),
            checks: NetworkNeed::None,
        },
        gpu: GpuPolicy {
            mps: false,
            cuda: false,
        },
        external_api_mocks: mocks,
        lockfiles: Vec::new(),
        hash: format!("engine-{}-1", stack.language()),
    }
}

// ----------------------------------------------------------------------------------- cards

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardsDraft {
    cards: Vec<CardDraft>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardDraft {
    slug: String,
    kind: String,
    title: String,
    instructions: String,
    milestone: String,
    depends_on: Vec<String>,
    owns_paths: Vec<String>,
    tests: Option<TestsDraft>,
    end_to_end: bool,
    size: String,
    context_files: Vec<String>,
    untrusted_inputs: bool,
    #[serde(default)]
    proofs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestsDraft {
    card: String,
    paths: Vec<String>,
    test_ids: Vec<String>,
}

pub(super) fn cards_schema() -> String {
    object(json!({"cards": cards_shape()})).to_string()
}

fn cards_shape() -> Value {
    let stages: Vec<_> = Milestone::ALL.iter().map(|m| m.as_str()).collect();
    let mut tests = object(json!({
        "card": text(), "paths": list(text()), "test_ids": list(text()),
    }));
    tests = optional(tests);
    list(object(json!({
        "slug": text(),
        "kind": choice(&["build", "test"]),
        "title": text(),
        "instructions": text(),
        "milestone": choice(&stages),
        "depends_on": list(text()),
        "owns_paths": list(text()),
        "tests": tests,
        "end_to_end": {"type": "boolean"},
        "size": choice(&["trivial", "small", "standard", "large"]),
        "context_files": list(text()),
        "untrusted_inputs": {"type": "boolean"},
        "proofs": list(text()),
    })))
}

/// A stored card in the shape of a draft.
pub(super) fn card(spec: &CardSpec) -> Value {
    let tests = spec.acceptance.as_ref();
    json!({
        "slug": spec.slug,
        "kind": spec.kind,
        "title": spec.title,
        "instructions": spec.instructions,
        "milestone": spec.milestone,
        "depends_on": spec.depends_on,
        "owns_paths": spec.owns_paths,
        "tests": tests.map(|t| json!({"card": t.card, "paths": t.paths, "test_ids": t.test_ids})),
        "end_to_end": spec.end_to_end,
        "size": spec.size_planned.as_str(),
        "context_files": spec.context_files,
        "untrusted_inputs": spec.untrusted_inputs,
        "proofs": spec.proofs,
    })
}

/// The id of each piece of feedback with the slugs of the cards that take it in.
pub(super) type Taken = Vec<(String, Vec<String>)>;

/// What an answer to feedback holds: its cards as [`cards`] reads them, and what they are for.
pub(super) type FeedbackAnswer = (Result<Vec<CardSpec>, Vec<IntakeError>>, Taken);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedbackDraft {
    cards: Vec<Value>,
    feedback: Vec<TakenDraft>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TakenDraft {
    id: String,
    cards: Vec<String>,
}

pub(super) fn feedback_schema() -> String {
    let taken = object(json!({"id": text(), "cards": list(text())}));
    object(json!({"cards": cards_shape(), "feedback": list(taken)})).to_string()
}

pub(super) fn feedback(
    answer: &str,
    stack: Stack,
    proofs: &[ProofStep],
) -> Result<FeedbackAnswer, Malformed> {
    let draft: FeedbackDraft = read(answer)?;
    let specs = if draft.cards.is_empty() {
        Ok(Vec::new())
    } else {
        cards(&json!({"cards": draft.cards}).to_string(), stack, proofs)?
    };
    let taken = draft.feedback.into_iter().map(|f| (f.id, f.cards));
    Ok((specs, taken.collect()))
}

/// How a milestone whose proofs failed is repaired.
pub(super) enum Repair {
    /// The result is wrong: its cards as [`cards`] reads them.
    Cards(Result<Vec<CardSpec>, Vec<IntakeError>>),
    /// The result is right: what stores the data that the failed proof shows. Nothing asks what
    /// these steps show, so that a wrong guess of the planner cannot hold up the milestone.
    Commands(Vec<ProofStep>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairDraft {
    cards: Vec<Value>,
    #[serde(default)]
    commands: Vec<CommandDraft>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandDraft {
    argv: Vec<String>,
    stdin: Option<String>,
}

pub(super) fn repair_schema() -> String {
    let command = object(json!({"argv": list(text()), "stdin": optional(text())}));
    object(json!({"cards": cards_shape(), "commands": list(command)})).to_string()
}

/// The start of the ids of the commands that a repair puts before the proof `failed`.
pub(super) fn stored_for(failed: &str) -> String {
    format!("{failed}-data-")
}

/// `failed` is the first proof of the design `bp` that failed.
pub(super) fn repair(
    answer: &str,
    bp: &Blueprint,
    failed: &str,
    python: &Path,
) -> Result<Repair, Malformed> {
    let draft: RepairDraft = read(answer)?;
    let stack = Stack::designed(bp);
    let proofs = &bp.contracts.verification.proofs;
    if draft.commands.is_empty() {
        let file = json!({"cards": draft.cards}).to_string();
        return Ok(Repair::Cards(cards(&file, stack, proofs)?));
    }
    if !draft.cards.is_empty() {
        return Err(Malformed("a repair has cards or commands, not both"));
    }
    let scored = |p: &ProofStep| p.proof_id == failed && p.expect.metric_check.is_some();
    if proofs.iter().any(scored) {
        return Err(Malformed(
            "a command that the manager scores runs in a copy of its own and sees nothing of the \
             commands before it: repair it with cards",
        ));
    }
    let python = python
        .to_str()
        .ok_or(Malformed("the interpreter path is not UTF-8"))?;
    let name = stored_for(failed);
    let numbers = proofs
        .iter()
        .filter_map(|p| p.proof_id.strip_prefix(&name)?.parse::<usize>().ok());
    let last = numbers.max().unwrap_or(0);
    let designed: Vec<_> = proofs.iter().filter_map(|p| p.command.as_ref()).collect();
    draft
        .commands
        .into_iter()
        .zip(last + 1..)
        .map(|(c, n)| {
            let step = ProofDraft {
                path: ProofPath::Success,
                argv: c.argv,
                stdin: c.stdin,
                exit_code: 0,
                stdout_contains: Vec::new(),
                http: None,
                metric: None,
            };
            let step = proof(&step, &format!("{name}{n}"), stack, python)?;
            let started = step.command.as_ref().map(program);
            if !designed.iter().any(|c| Some(program(c)) == started) {
                return Err(Malformed(
                    "a command before a proof starts the program that a proof of the design starts",
                ));
            }
            Ok(ProofStep {
                required: false,
                ..step
            })
        })
        .collect::<Result<_, _>>()
        .map(Repair::Commands)
}

/// The start of a command that says which program runs, without what the program is told. With a
/// launcher that is also what it starts, so `python -c` with some code is another program than
/// `python -m notes`.
fn program(command: &CommandSpec) -> Vec<&str> {
    // The manager put its own interpreter in the place of the first word.
    let first = match command.display.split(' ').next().unwrap_or_default() {
        "python3" => "python",
        first => first,
    };
    let words = match first {
        "python" | "node" | "sh" | "bash" => 1,
        "go" | "cargo" | "npm" | "npx" => 2,
        _ => return vec![first],
    };
    let argv = &command.argv;
    let mut rest = argv.iter().skip(words);
    let started = rest.position(|a| a == "--" || !a.starts_with('-'));
    let end = started.map_or(argv.len(), |n| words + n + 1);
    std::iter::once(first)
        .chain(argv[1..end].iter().map(String::as_str))
        .collect()
}

/// The cards of a draft, through the same reader as a card file a person writes (§3.1). The
/// engine writes `done_criteria`: the design's runner on the card's own test files, one passing
/// test for each named one, and the driving proofs of the design the card is to pass by itself.
pub(super) fn cards(
    answer: &str,
    stack: Stack,
    proofs: &[ProofStep],
) -> Result<Result<Vec<CardSpec>, Vec<IntakeError>>, Malformed> {
    let draft: CardsDraft = read(answer)?;
    let file: Vec<Value> = draft
        .cards
        .iter()
        .map(|c| {
            let mut card = json!({
                "slug": c.slug,
                "kind": c.kind,
                "title": c.title,
                "instructions": c.instructions,
                "milestone": c.milestone,
                "depends_on": c.depends_on,
                "owns_paths": c.owns_paths,
                "size_planned": c.size,
                "context_files": c.context_files,
                "untrusted_inputs": c.untrusted_inputs,
                "end_to_end": c.end_to_end,
            });
            if let Some(t) = &c.tests {
                card["acceptance"] =
                    json!({"card": t.card, "paths": t.paths, "test_ids": t.test_ids});
                let mut criteria = vec![criterion_value(&own_tests(stack, &t.paths, &t.test_ids)?)];
                criteria.extend(c.proofs.iter().map(|id| json!({"proof": id})));
                card["done_criteria"] = json!(criteria);
            }
            Ok(card)
        })
        .collect::<Result<_, _>>()?;
    let read = parse_cards(&json!({"cards": file}).to_string());
    Ok(read.and_then(|specs| {
        let known = |id: &String| proofs.iter().any(|p| p.proof_id == *id);
        let unknown: Vec<_> = specs
            .iter()
            .flat_map(|s| s.proofs.iter().map(move |id| (s, id)))
            .filter(|(_, id)| !known(id))
            .map(|(s, id)| IntakeError {
                code: Code::Ref,
                slug: Some(s.slug.clone()),
                why: Why::UnknownProof(id.clone()),
            })
            .collect();
        if unknown.is_empty() {
            Ok(specs)
        } else {
            Err(unknown)
        }
    }))
}

/// The check the engine writes for a card with tests: the runner on their files.
pub(super) fn own_tests(
    stack: Stack,
    paths: &[String],
    test_ids: &[String],
) -> Result<DoneCriterion, Malformed> {
    let files = match stack {
        Stack::Pytest => pytest_args(paths, test_ids)?,
        _ => paths.to_vec(),
    };
    Ok(DoneCriterion {
        runner: stack.runner().to_owned(),
        argv: stack.on_files(&files),
        expect: Expect {
            tests_min: test_ids.len().max(1) as i64,
            failed: 0,
            skipped: 0,
        },
    })
}

/// The files and folders pytest is given for a card's test paths. Those may also be globs and
/// the data files a test reads, and one argument pytest cannot collect stops its whole run.
fn pytest_args(paths: &[String], test_ids: &[String]) -> Result<Vec<String>, Malformed> {
    let mut args = Vec::new();
    for path in paths {
        let folder = protected::literal_prefix(path);
        if protected::is_literal(path) {
            args.extend(path.ends_with(".py").then(|| path.clone()));
        } else if norm_glob(path) == format!("{folder}/**") {
            args.push(folder);
        } else {
            let files = test_ids.iter().filter_map(|id| id.split("::").next());
            let named = files.filter(|f| protected::glob_match(f, path, true));
            args.extend(named.map(str::to_owned));
        }
    }
    let mut seen = BTreeSet::new();
    args.retain(|a| seen.insert(a.clone()));
    if args.is_empty() {
        // Without an argument pytest runs every test of the repository.
        return Err(Malformed(
            "the test paths of a card name no Python test file",
        ));
    }
    Ok(args)
}

/// Intake refusals as the screen's violations: a code, the card, and as `reason` the names and
/// paths the rule found in the file, which `origin` wrote.
pub(super) fn violations(errors: &[IntakeError], origin: TextOrigin) -> Vec<Violation> {
    errors
        .iter()
        .map(|e| {
            let code = e.code.as_str();
            let found = e.why.found().map(|text| {
                let text = clean_text(&text);
                let max = Violation::REASON_MAX_CHARS;
                let mut reason =
                    DisplayText::new(text.chars().take(max).collect::<String>(), origin);
                reason.truncated = text.chars().count() > max;
                reason
            });
            Violation {
                field_path: e
                    .slug
                    .as_ref()
                    .map_or_else(|| "cards".to_owned(), |s| format!("cards.{s}")),
                code: code.to_owned(),
                message: MessageRef {
                    key: MessageKey::ViolationIntake,
                    args: BTreeMap::from([("code".to_owned(), Scalar::Str(code.to_owned()))]),
                    text_args: BTreeMap::new(),
                },
                reason: found,
            }
        })
        .collect()
}

/// What intake noticed about the accepted card `slug` and its author may want to change.
fn notes(tried: &IntakeResult, slug: &str) -> Option<Vec<MessageRef>> {
    let card = tried.cards.iter().find(|a| a.card.spec.slug == slug)?;
    let line = |key, text_args| MessageRef {
        key,
        args: BTreeMap::new(),
        text_args,
    };
    let about = |key, path: &str| {
        let path = DisplayText::new(clean_text(path), TextOrigin::Model);
        line(key, BTreeMap::from([("path".to_owned(), path)]))
    };
    let notes: Vec<_> = card
        .notes
        .iter()
        .filter_map(|note| match note {
            Note::SizeRaised => Some(line(MessageKey::PlanNoteSizeRaised, BTreeMap::new())),
            Note::InstructionTestFile(p) => Some(about(MessageKey::PlanNoteNamesTestFile, p)),
            Note::InstructionOutside(p) => Some(about(MessageKey::PlanNoteNamesOutsideFile, p)),
            Note::JoinedOldest(name, _) => {
                let name = DisplayText::new(clean_text(name), TextOrigin::Model);
                let args = BTreeMap::from([("lineage".to_owned(), name)]);
                Some(line(MessageKey::PlanNoteJoinedLineage, args))
            }
            Note::HeldLineages(_) => None,
        })
        .take(PlanCard::NOTES_MAX)
        .collect();
    (!notes.is_empty()).then_some(notes)
}

pub(in crate::manager) fn milestone_of(spec: &CardSpec) -> Option<Milestone> {
    Milestone::ALL
        .into_iter()
        .find(|m| spec.milestone.as_deref() == Some(m.as_str()))
}

/// Screen 3's table for a card file. A card belongs to the zone its paths lie in; a test card
/// usually lies in none.
pub(super) fn preview(
    specs: &[CardSpec],
    bp: &Blueprint,
    rounds: i64,
    violations: Vec<Violation>,
    limit_safety: LimitSafety,
    tried: &IntakeResult,
) -> PlanPreview {
    let zone_of = |spec: &CardSpec| {
        bp.contracts
            .work
            .zones
            .iter()
            .find(|z| {
                !spec.owns_paths.is_empty()
                    && spec.owns_paths.iter().all(|p| {
                        z.owns_paths
                            .iter()
                            .any(|zone| protected::globs_may_overlap(p, zone, true))
                    })
            })
            .map(|z| z.zone_id.clone())
    };
    // Intake may have raised it.
    let size = |spec: &CardSpec| {
        let mut cards = tried.cards.iter().map(|a| &a.card.spec);
        let taken = cards.find(|s| s.slug == spec.slug).unwrap_or(spec);
        taken.size_planned
    };
    let count = |only_m1: bool| {
        specs
            .iter()
            .filter(|s| !only_m1 || milestone_of(s) == Some(Milestone::M1))
            .count()
    };
    PlanPreview {
        cards: specs
            .iter()
            .map(|s| PlanCard {
                card_id: None,
                slug: s.slug.clone(),
                title: DisplayText::new(crate::redact::redact(&s.title), TextOrigin::Model),
                kind: s.kind,
                milestone: milestone_of(s).unwrap_or(Milestone::M3),
                zone_id: zone_of(s),
                depends_on: s.depends_on.clone(),
                playbook: bp.playbook,
                arena: false,
                requirement_ids: None,
                difficulty: Some(difficulty(size(s))),
                route: None,
                model: None,
                skills: None,
                notes: notes(tried, &s.slug),
            })
            .collect(),
        review_rounds: rounds,
        violations,
        m1_eta: eta("m1", Some(count(true))),
        total_eta: eta("total", Some(count(false))),
        limit_safety,
        one_way: None,
    }
}

/// A first estimate by the number of cards. No time is given before one was measured.
fn eta(stage: &str, cards: Option<usize>) -> EtaEstimate {
    EtaEstimate {
        stage: stage.to_owned(),
        elapsed_s: 0,
        min_s: None,
        max_s: None,
        tier: cards.map(|n| match n {
            0..=2 => EstimateTier::Short,
            3..=8 => EstimateTier::Medium,
            _ => EstimateTier::Long,
        }),
        provisional: true,
        overrun_reason: None,
        from_history: false,
    }
}

/// What a plan needs beyond intake (§25.4): every card in a milestone, a first demo, and no
/// card that waits for the end-to-end one, which itself waits for every build card.
pub(super) fn plan_problem(specs: &[CardSpec]) -> Option<&'static str> {
    if specs.iter().any(|s| milestone_of(s).is_none()) {
        return Some("milestone_missing");
    }
    if !specs
        .iter()
        .any(|s| s.kind != CardKind::Plan && milestone_of(s) == Some(Milestone::M1))
    {
        return Some("m1_empty");
    }
    let last: Vec<_> = specs
        .iter()
        .filter(|s| s.end_to_end)
        .map(|s| &s.slug)
        .collect();
    if specs
        .iter()
        .any(|s| s.depends_on.iter().any(|on| last.contains(&on)))
    {
        return Some("depends_on_end_to_end");
    }
    None
}
