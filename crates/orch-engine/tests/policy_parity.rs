//! Parity of `orch_engine::policy` with the frozen Python reference
//! (`src/orch/control/schema.py`, `snapshot.py`): concurrency-key names, one `policy.toml`
//! through the checks a bundle's file gets, the secret scan, texts `tomllib` refuses or only
//! TOML 1.1 allows, one `aliases.toml` with one `routes.toml` read and resolved into
//! offerings, one `hosts.toml`, whole bundles with the checks `orch policy apply` adds, the
//! diff and hash of two bundles, control folders on disk read and prepared for an apply,
//! applies recorded in a database (`orch_engine::manager::apply`), and the templates
//! `orch init` writes (`orch_engine::policy::init`).
//!
//! The driver (`tests/parity/policy_driver.py`) builds seeded cases and prints each with the
//! reference's answer. The engine holds no sentence, so this test words each problem the
//! way the reference does and compares the text. The reference keeps a table's keys in the
//! file's order and the engine in sorted order, so a case's problems are compared as sorted
//! lists. A syntax problem carries another parser's message, so only its kind is compared.
//!
//! The departure table (`WHY`, `DEPARTURES`) holds the cases where the engine answers
//! differently on purpose (PORT_DEFECTS.md §2). The test sends their texts to the driver,
//! and each must get the engine answer the table gives and an answer the reference does not.
//! GA-2 is the integer range, whose bounds `integers_read_up_to_i64_bounds` also fixes. The
//! secret scan's departures, GA-3 and GA-4, are the redaction port's (`tests/redact_parity.rs`
//! GA-3, GA-4), which `secret_scan_departures_are_the_redaction_ports` checks in a control
//! file. GA-5, the router's (`tests/router_parity.rs` GA-1), is a whole bundle's:
//! `bundle_departures_are_the_routers` checks it. GA-6 is Codex, on in the engine and off
//! in the reference: its rows read Codex aliases and routes, and the tables and harness
//! lists are compared without it.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use orch_engine::manager::apply::{self as ap, Applied, ApplyFailure};
use orch_engine::policy::control as ct;
use orch_engine::policy::hosts::{self as hs, HostConfig, HostKind};
use orch_engine::policy::init;
use orch_engine::policy::routes as rt;
use orch_engine::policy::schema::{self as sc, At, Number, Policy, Problem, ProblemKind, Type};
use orch_engine::policy::snapshot::{self as sn, Files};
use orch_engine::router::{Offering, same_model};
use serde_json::{Value, json};

/// Why the engine departs from the reference.
const WHY: &[(&str, &str)] = &[
    (
        "GA-1",
        "PORT_DEFECTS.md P4b-18: a nan or an infinity anywhere in a control file is refused \
         with its own problem, and a value holding one outside any table is not read further \
         (a table still is); the reference took NaN behind `<=`/`<` checks and infinities \
         where only a lower bound applies",
    ),
    (
        "GA-2",
        "integers are the `toml` crate's i64: a text with an integer outside \
         i64::MIN..=i64::MAX is a syntax problem, where `tomllib` reads any integer; no \
         control key needs one that large",
    ),
    (
        "GA-3",
        "tests/redact_parity.rs GA-3: the secret scan finds a random-looking URL password; \
         the reference has no URL pattern",
    ),
    (
        "GA-4",
        "tests/redact_parity.rs GA-4: the secret scan finds a JSON web token; the reference \
         has no JWT pattern",
    ),
    (
        "GA-5",
        "tests/router_parity.rs GA-1: the bundle checks compare models with the router's \
         `same_model`, where `.` and `_` split name parts as `-` does, so `x-4-5` and `x-4.5` \
         are one model; the reference takes them for two",
    ),
    (
        "GA-6",
        "DECISIONS_2026-12-09.md §4 item 2: Codex is on. The reference turns the codex \
         harness off; the engine takes it on the codex_chatgpt subscription route with openai \
         models and an effort the Codex adapter takes, which it must name, as \
         manager/applied.rs reads snapshots",
    ),
    (
        "GA-7",
        "DESIGN.md §32.2: policy.toml takes the v5 keys the screens' settings use ([approval], \
         [run], [landing], [quality], [seed], ui.locale, ui.mouse, ui.autocomplete, \
         alerts.desktop, alerts.tab_title_badge, quota.save_order, the v5 [credits] keys, \
         [parser], [skills]), all optional with the §32.2 defaults; the v4 reference refuses \
         them as unknown keys. The policy.toml template orch init writes holds the first \
         onboarding's 20% reserve where the reference's holds 0; a file without the key \
         still reads 0",
    ),
    (
        "GA-8",
        "DESIGN.md §7.4 (owner decision 2026-12-24): policy.toml takes [memory] max_workers, \
         \"auto\" or 1 to 64, the one place a person sets how many workers run at once; the v4 \
         reference refuses it as a concurrency key, as both still refuse any other such key",
    ),
    (
        "GA-9",
        "DESIGN.md §23.1, §34 question 2: a setup whose offerings are all of one model is \
         taken, and the person accepts the single judge goal by goal; the reference refuses \
         it for want of a verifier of another model",
    ),
    (
        "GA-10",
        "DESIGN.md §27.8 rule 13: the rubric orch init writes names the v5 items a finding \
         starts with (comment_flood, symptom_patch, implementation_test, feature_map_stale); \
         the v4 reference's has none",
    ),
];

/// A routes.toml of the driver's good alias for every role, `test` with a Codex offering
/// after it (GA-6).
macro_rules! codex_routes {
    ($codex:literal) => {
        concat!(
            "[roles.plan]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }]\n",
            "[roles.test]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }, ",
            $codex,
            "]\n[roles.build]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }]\n",
            "[roles.verify]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }]\n",
            "[roles.chore]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }]\n",
        )
    };
}

/// The bundle checks' departure (GA-5): build, test and chore on a Claude alias `x-4-5`
/// (anthropic), the only verifier an agy alias `x-4.5` (google). The engine finds one model
/// under two vendors and no verifier of another model for each judged role.
fn bundle_departures() -> Vec<(&'static str, BTreeMap<String, String>, Vec<&'static str>)> {
    let claude = "{ harness = \"claude\", route = \"claude_plan\", model = \"cx\" }";
    let agy = "{ harness = \"agy\", route = \"google_plan\", model = \"gx\" }";
    let routes: String = rt::ROLE_NAMES
        .iter()
        .map(|role| {
            let o = if *role == "verify" { agy } else { claude };
            format!("[roles.{role}]\nofferings = [{o}]\n")
        })
        .collect();
    let files = [
        (
            sc::ALIASES,
            "[harness.agy.gx]\nmodel = \"x-4.5\"\nvendor = \"google\"\n\
             [harness.claude.cx]\nmodel = \"x-4-5\"\nvendor = \"anthropic\"\n"
                .to_string(),
        ),
        (sc::HOSTS, "[hosts.mac]\nkind = \"mac\"\n".to_string()),
        (sc::POLICY, String::new()),
        (sc::ROUTES, routes),
        ("rubrics/default.md", "judge\n".to_string()),
    ]
    .into_iter()
    .map(|(n, t)| (n.to_string(), t))
    .collect();
    vec![(
        "GA-5",
        files,
        vec![
            "aliases.toml harness.agy.gx same_model_other_vendor",
            "routes.toml roles.build no_cross_verifier",
            "routes.toml roles.chore no_cross_verifier",
            "routes.toml roles.test no_cross_verifier",
        ],
    )]
}

/// Integers at and just past i64's bounds, under a key that takes any integer from 1 up.
const I64_MAX: &str = "[merge_queue]\nbackpressure_threshold_min = 9223372036854775807\n";
const I64_MIN: &str = "[merge_queue]\nbackpressure_threshold_min = -9223372036854775808\n";
const PAST_MAX: &str = "[merge_queue]\nbackpressure_threshold_min = 9223372036854775808\n";
const PAST_MIN: &str = "[merge_queue]\nbackpressure_threshold_min = -9223372036854775809\n";

/// The secret scan's departures (GA-3, GA-4): a control file's comment holding a URL
/// password or a JSON web token, made at run time as `tests/redact_parity.rs` makes them.
fn secret_departures() -> Vec<(&'static str, String, &'static str)> {
    let pw = "Zx8qL2mN5pR7tV9wY3bC";
    let jwt = format!(
        "eyJ{}.eyJ{}.{}",
        "hbGc".repeat(4),
        "zdWI".repeat(4),
        "Sf_x-".repeat(4)
    );
    vec![
        (
            "GA-3",
            format!("# mirror: https://bob:{pw}@git.example.com/r.git\n[quota]\n"),
            "url_password",
        ),
        ("GA-4", format!("[quota]\n# id={jwt};\n"), "jwt"),
    ]
}

/// The cases: id, file, its text, the engine's problems as `<file> <where> <code>`. For
/// `aliases.toml` or `routes.toml` the driver gives the bundle's other file, a good one.
const DEPARTURES: &[(&str, &str, &str, &[&str])] = &[
    (
        "GA-1",
        sc::POLICY,
        "[placement]\ntransfer_time_to_gib_per_min = inf\n",
        &["policy.toml placement.transfer_time_to_gib_per_min non_finite"],
    ),
    (
        "GA-1",
        sc::POLICY,
        "[placement]\ntransfer_time_to_gib_per_min = nan\n",
        &["policy.toml placement.transfer_time_to_gib_per_min non_finite"],
    ),
    (
        "GA-1",
        sc::POLICY,
        "[alerts]\ncost_usd_thresholds = [1.0, inf]\n",
        &["policy.toml alerts.cost_usd_thresholds[1] non_finite"],
    ),
    (
        "GA-1",
        sc::POLICY,
        "[alerts]\ncost_usd_thresholds = [nan, 2]\n",
        &["policy.toml alerts.cost_usd_thresholds[0] non_finite"],
    ),
    (
        "GA-1",
        sc::POLICY,
        "[quota]\nhuman_reserve_pct = -inf\n",
        &["policy.toml quota.human_reserve_pct non_finite"],
    ),
    (
        "GA-1",
        sc::POLICY,
        "[ui]\nintent_enabled = { a = nan }\n",
        &[
            "policy.toml ui.intent_enabled wrong_type",
            "policy.toml ui.intent_enabled.a non_finite",
        ],
    ),
    (
        "GA-1",
        sc::POLICY,
        "[alerts]\ncost_usd_thresholds = [1, { a = -inf }]\n",
        &[
            "policy.toml alerts.cost_usd_thresholds not_positive_numbers",
            "policy.toml alerts.cost_usd_thresholds[1].a non_finite",
        ],
    ),
    (
        "GA-1",
        sc::POLICY,
        "[ui]\nzoom = inf\n",
        &[
            "policy.toml ui.zoom non_finite",
            "policy.toml ui.zoom unknown_key",
        ],
    ),
    (
        "GA-1",
        sc::ALIASES,
        "[harness.claude.opus]\nmodel = \"m\"\nvendor = \"anthropic\"\n\
         [harness.claude.x]\nmodel = inf\nvendor = \"anthropic\"\n",
        &["aliases.toml harness.claude.x.model non_finite"],
    ),
    (
        "GA-1",
        sc::ALIASES,
        "[harness.claude.opus]\nmodel = \"m\"\nvendor = \"anthropic\"\nz = { a = nan }\n",
        &[
            "aliases.toml harness.claude.opus.z unknown_key",
            "aliases.toml harness.claude.opus.z.a non_finite",
        ],
    ),
    (
        "GA-1",
        sc::ROUTES,
        "roles = nan\n",
        &["routes.toml roles non_finite"],
    ),
    // hosts.toml: the reference took the first four and reported the last two otherwise.
    (
        "GA-1",
        sc::HOSTS,
        "[hosts.m]\nkind = \"mac\"\nmemory_gib_hint = nan\n",
        &["hosts.toml hosts.m.memory_gib_hint non_finite"],
    ),
    (
        "GA-1",
        sc::HOSTS,
        "[hosts.m]\nkind = \"mac\"\nmemory_gib_hint = inf\n",
        &["hosts.toml hosts.m.memory_gib_hint non_finite"],
    ),
    (
        "GA-1",
        sc::HOSTS,
        "[hosts.v]\nkind = \"ssh_vm\"\nssh_target = \"vm\"\nusd_per_hour = nan\n",
        &["hosts.toml hosts.v.usd_per_hour non_finite"],
    ),
    (
        "GA-1",
        sc::HOSTS,
        "[hosts.v]\nkind = \"ssh_vm\"\nssh_target = \"vm\"\nusd_per_hour = inf\n",
        &["hosts.toml hosts.v.usd_per_hour non_finite"],
    ),
    (
        "GA-1",
        sc::HOSTS,
        "[hosts.m]\nkind = \"mac\"\nmemory_gib_hint = -inf\n",
        &["hosts.toml hosts.m.memory_gib_hint non_finite"],
    ),
    (
        "GA-1",
        sc::HOSTS,
        "[hosts.v]\nkind = \"ssh_vm\"\nssh_target = \"vm\"\nagy_worker_users = [nan]\n",
        &["hosts.toml hosts.v.agy_worker_users[0] non_finite"],
    ),
    (
        "GA-2",
        sc::POLICY,
        PAST_MAX,
        &["policy.toml File toml_syntax"],
    ),
    (
        "GA-2",
        sc::POLICY,
        PAST_MIN,
        &["policy.toml File toml_syntax"],
    ),
    (
        "GA-6",
        sc::ALIASES,
        "[harness.claude.opus]\nmodel = \"claude-opus-5-5\"\nvendor = \"anthropic\"\n\
         [harness.codex.writer]\nmodel = \"test-model\"\nvendor = \"openai\"\n",
        &[],
    ),
    (
        "GA-6",
        sc::ALIASES,
        "[harness.claude.opus]\nmodel = \"claude-opus-5-5\"\nvendor = \"anthropic\"\n\
         [harness.codex.writer]\nmodel = \"test-model\"\nvendor = \"anthropic\"\n",
        &["aliases.toml harness.codex.writer.vendor wrong_vendor"],
    ),
    (
        "GA-6",
        sc::ROUTES,
        codex_routes!(
            "{ harness = \"codex\", route = \"codex_chatgpt\", model = \"writer\", effort = \"high\" }"
        ),
        &["aliases.toml Table(\"harness.codex.writer\") alias_missing"],
    ),
    (
        "GA-6",
        sc::ROUTES,
        codex_routes!("{ harness = \"codex\", route = \"codex_chatgpt\", model = \"writer\" }"),
        &["routes.toml roles.test.offerings[1].effort effort_missing"],
    ),
    (
        "GA-6",
        sc::ROUTES,
        codex_routes!(
            "{ harness = \"codex\", route = \"codex_chatgpt\", model = \"writer\", effort = \"max\" }"
        ),
        &["routes.toml roles.test.offerings[1].effort unknown_effort"],
    ),
    (
        "GA-6",
        sc::ROUTES,
        codex_routes!(
            "{ harness = \"codex\", route = \"openai_api\", model = \"writer\", effort = \"high\" }"
        ),
        &["routes.toml roles.test.offerings[1].route api_route"],
    ),
    (
        "GA-7",
        sc::POLICY,
        "[approval]\ndefault = \"auto\"\n[run]\nmode = \"unattended\"\n[landing]\ndefault = \"main\"\n\
         [quality]\npremise_review_after = 0\nverify_share_target = 0.5\narena = \"off\"\n\
         [seed]\nguardrails = \"off\"\n[ui]\nlocale = \"en\"\nmouse = false\nautocomplete = false\n\
         [alerts]\ndesktop = true\ntab_title_badge = false\n",
        &[],
    ),
    (
        "GA-7",
        sc::POLICY,
        "[quality]\npremise_review_after = 1\nverify_share_target = 1.5\n",
        &[
            "policy.toml quality.premise_review_after not_allowed_number",
            "policy.toml quality.verify_share_target not_between",
        ],
    ),
    (
        "GA-7",
        sc::POLICY,
        "[ui]\nlocale = \"fr\"\nintent_enabled = false\n[landing]\ndefault = \"pr\"\n",
        &[
            "policy.toml ui.locale not_one_of",
            "policy.toml landing.default not_one_of",
        ],
    ),
    (
        "GA-7",
        sc::POLICY,
        "[quota]\nhuman_reserve_pct = 20\nsave_order = [\"google\", \"anthropic\"]\n\
         [credits]\nallow_api_fallback = true\napi_daily_cap_usd = 2.5\napi_use_when = \"always\"\n\
         [parser]\nenabled = false\npins = { build = \"claude.claude_plan.opus.none\" }\n\
         [skills]\nauto_scan = false\ndisabled = [\"K1\"]\n",
        &[],
    ),
    (
        "GA-7",
        sc::POLICY,
        "[quota]\nsave_order = [\"google\", \"google\"]\n[credits]\napi_daily_cap_usd = 0\n\
         [parser]\npins = { review = \"x\" }\n[skills]\ndisabled = [\"\"]\n",
        &[
            "policy.toml quota.save_order not_distinct_choices",
            "policy.toml credits.api_daily_cap_usd too_small",
            "policy.toml parser.pins not_role_map",
            "policy.toml skills.disabled not_distinct_skill_ids",
        ],
    ),
];

/// The templates whose text departs from the reference's, with the id of why: the
/// reference's `routes.toml` keeps Codex off and its example on an API route, its
/// `policy.toml` keeps no reserve, and its rubric has no named items.
const TEMPLATE_DEPARTURES: &[(&str, &str)] = &[
    ("GA-6", sc::ROUTES),
    ("GA-6", sc::ALIASES),
    ("GA-7", sc::POLICY),
    ("GA-10", RUBRIC),
];
const RUBRIC: &str = "rubrics/default.md";

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let departures: Vec<Value> = DEPARTURES
        .iter()
        .map(|d| json!({ "file": d.1, "text": d.2 }))
        .collect();
    let secrets: Vec<(&str, String)> = secret_departures()
        .into_iter()
        .map(|(_, text, _)| (sc::POLICY, text))
        .collect();
    let bundles: Vec<BTreeMap<String, String>> = bundle_departures()
        .into_iter()
        .map(|(_, files, _)| files)
        .collect();
    run_driver(&json!({
        "departures": departures,
        "bounds": [I64_MAX, I64_MIN],
        "secret_departures": secrets,
        "bundle_departures": bundles,
    }))
});

/// The driver's answer to `input`, sent on its standard input.
fn run_driver(input: &Value) -> Value {
    let root: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/policy_driver.py"))
        .arg(root.join("src"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python3 must be on PATH for the parity test");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.to_string().as_bytes())
        .expect("the driver reads its input");
    let out = child.wait_with_output().expect("the driver runs");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
}

fn s(v: &Value) -> &str {
    v.as_str().expect("a string")
}

fn cases(key: &str) -> &'static [Value] {
    REFERENCE[key].as_array().expect("cases")
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("a list")
        .iter()
        .map(|x| s(x).to_string())
        .collect()
}

/// Python's `repr()` of a float: the shortest digits that read back, in exponent form when
/// the exponent is below -4 or at least 16.
fn py_float(f: f64) -> String {
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').expect("an exponent");
    let exp: i32 = exp.parse().expect("an integer exponent");
    if (-4..16).contains(&exp) {
        let plain = format!("{f}");
        if plain.contains('.') {
            plain
        } else {
            format!("{plain}.0")
        }
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exp.abs())
    }
}

/// Python's `repr()` of a text, for the printable characters the driver uses.
fn py_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        assert!(
            !c.is_control(),
            "the driver writes printable text: {text:?}"
        );
        if c == '\\' || c == quote {
            out.push('\\');
        }
        out.push(c);
    }
    out.push(quote);
    out
}

fn number(n: Number) -> String {
    match n {
        Number::Int(i) => i.to_string(),
        Number::Float(f) => py_float(f),
    }
}

fn type_name(t: Type) -> String {
    let key = match t {
        Type::Bool => "bool",
        Type::Int => "int",
        Type::Float => "float",
        // No reference key takes one: its sentence is the string's.
        Type::Str | Type::IntOrAuto => "str",
        Type::List => "list",
        Type::Table => "dict",
    };
    s(&REFERENCE["type_names"][key]).to_string()
}

/// The reference's sentence for a problem.
/// The sections and keys of `policy.toml` that only v5 has (GA-7, GA-8).
const V5_POLICY_NAMES: &[&str] = &[
    "approval",
    "run",
    "landing",
    "quality",
    "seed",
    "locale",
    "mouse",
    "autocomplete",
    "desktop",
    "tab_title_badge",
    "save_order",
    "allow_api_fallback",
    "api_daily_cap_usd",
    "api_use_when",
    "parser",
    "skills",
    "max_workers",
];

fn ko(p: &Problem) -> String {
    let at = match &p.at {
        At::File => String::new(),
        At::Table(path) => format!(" [{path}]"),
        At::Key(path) => format!(" {path}"),
        At::Line(n) => format!(" {n}번째 줄"),
    };
    // A pair of aliases is named by both places.
    let at = match &p.kind {
        ProblemKind::SameModelOtherVendor { other, .. } => format!("{at} / {other}"),
        _ => at,
    };
    let what = match &p.kind {
        ProblemKind::Syntax { .. } => "TOML 문법 오류: ".to_string(),
        ProblemKind::ConcurrencyKey => {
            "동시 실행 개수를 고정하는 키는 쓸 수 없습니다. 개수는 측정으로 정합니다".to_string()
        }
        ProblemKind::Secret { kind } => {
            format!("비밀값처럼 보이는 값({kind})이 있습니다. 비밀값은 키체인에 넣으세요")
        }
        // The reference does not list the v5 policy keys (GA-7, GA-8).
        ProblemKind::UnknownKey { allowed } => format!(
            "모르는 키입니다. 쓸 수 있는 키: {}",
            allowed
                .iter()
                .filter(|k| !(p.file == sc::POLICY && V5_POLICY_NAMES.contains(k)))
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ProblemKind::WrongType { want } => format!("{} 값이어야 합니다", type_name(*want)),
        ProblemKind::NotOneOf { allowed, got } => format!(
            "{} 중 하나여야 합니다 (지금 {})",
            joined_quoted(allowed),
            py_str(got)
        ),
        ProblemKind::NotBetween { lo, hi, got } => {
            format!("{lo}~{hi} 사이여야 합니다 (지금 {})", number(*got))
        }
        // The reference has no sentence for these: only v5 keys have the checks (GA-7).
        ProblemKind::NotAllowedNumber { allowed, got } => {
            let allowed: Vec<String> = allowed.iter().map(ToString::to_string).collect();
            format!("{} 중 하나여야 합니다 (지금 {got})", allowed.join(" 또는 "))
        }
        ProblemKind::NotDistinctChoices { allowed } => {
            format!(
                "{} 중에서 겹치지 않게 적어야 합니다",
                joined_quoted(allowed)
            )
        }
        ProblemKind::NotDistinctSkillIds => "스킬 ID(K…)를 겹치지 않게 적어야 합니다".to_string(),
        ProblemKind::NotRoleMap { roles } => {
            format!(
                "{} 역할마다 offering 하나를 적어야 합니다",
                roles.join(", ")
            )
        }
        ProblemKind::PinNotInRole { offering } => {
            format!("이 역할의 offering이 아닙니다 ({})", py_str(offering))
        }
        ProblemKind::TooSmall { lo, strict, got } => {
            if *strict {
                format!("{lo}보다 커야 합니다 (지금 {})", number(*got))
            } else {
                format!("{lo} 이상이어야 합니다 (지금 {})", number(*got))
            }
        }
        ProblemKind::NotPositiveNumbers => "0보다 큰 숫자 목록이어야 합니다".to_string(),
        ProblemKind::NotRising => "작은 값부터 커지는 순서여야 합니다".to_string(),
        ProblemKind::UrlNotKeychainItem => "URL이 아니라 키체인 항목 이름을 적으세요".to_string(),
        ProblemKind::Missing => "빠졌습니다".to_string(),
        ProblemKind::UnknownHarness { got } => format!(
            "하네스는 {}만 쓸 수 있습니다 (지금 {})",
            without_codex(&rt::HARNESSES).join(" 또는 "),
            py_str(got)
        ),
        ProblemKind::BadAliasName { got } => {
            let name = "별칭 이름은 영문, 숫자, _, -만 씁니다";
            match got {
                None => name.to_string(),
                Some(got) => format!("{name} (지금 {})", py_str(got)),
            }
        }
        ProblemKind::WrongVendor {
            harness,
            allowed,
            got,
        } => format!(
            "{harness} 하네스에는 {}만 씁니다 (지금 {})",
            joined_quoted(allowed),
            py_str(got)
        ),
        ProblemKind::BadModelName => "공백이나 '-'로 시작하는 이름은 쓸 수 없습니다".to_string(),
        ProblemKind::MissingRole => {
            "빠졌습니다. 이 역할의 offering을 하나 이상 적으세요".to_string()
        }
        ProblemKind::EmptyOfferings => "비어 있습니다. offering을 하나 이상 적으세요".to_string(),
        ProblemKind::DuplicateOffering { id } => {
            format!("같은 offering이 이 역할에 두 번 있습니다 ({id})")
        }
        ProblemKind::ApiRoute { route, allowed } => format!(
            "\"{route}\"는 API 경로라 P3부터 씁니다. 지금은 {}만 씁니다",
            without_codex(allowed).join(", ")
        ),
        ProblemKind::UnknownRoute { got, allowed } => format!(
            "모르는 경로입니다 ({}). 쓸 수 있는 값: {}",
            py_str(got),
            without_codex(allowed).join(", ")
        ),
        // The reference has no sentence for it: Codex is off there (GA-6).
        ProblemKind::EffortMissing { harness } => format!("{harness}에는 effort를 적어야 합니다"),
        ProblemKind::RouteHarness { route, harness } => {
            format!("\"{route}\"는 {harness} 하네스로만 씁니다")
        }
        ProblemKind::UnknownEffort {
            harness,
            allowed,
            got,
        } => format!(
            "{harness}에는 {} 중 하나를 씁니다 (지금 {})",
            allowed.join(", "),
            py_str(got)
        ),
        ProblemKind::AliasMissing { uses } => format!(
            "없습니다. model과 vendor를 적어 추가하세요 (쓰는 곳: {} {})",
            sc::ROUTES,
            uses.join(", ")
        ),
        ProblemKind::AliasModelEmpty { harness, uses } => format!(
            "비어 있습니다. {} (쓰는 곳: {} {})",
            s(&REFERENCE["tables"]["model_hint"][harness.as_str()]),
            sc::ROUTES,
            uses.join(", ")
        ),
        ProblemKind::BadHostName => "장소 이름은 영문, 숫자, _, -만 씁니다".to_string(),
        ProblemKind::HostKindMissing => format!("빠졌습니다. {} 중 하나를 적으세요", host_kinds()),
        ProblemKind::UnknownHostKind { got } => {
            format!("{} 중 하나여야 합니다 (지금 {})", host_kinds(), py_str(got))
        }
        ProblemKind::NotPositive => "0보다 커야 합니다".to_string(),
        ProblemKind::Negative => "0 이상이어야 합니다".to_string(),
        ProblemKind::ImageMissing => {
            "빠졌습니다. 테스트 도구를 넣어 만든 R2 이미지 이름을 적으세요".to_string()
        }
        ProblemKind::BadImage { got } => {
            format!("이미지 이름 꼴이 아닙니다 (지금 {})", py_str(got))
        }
        ProblemKind::SshTargetMissing => "빠졌습니다. user@host 꼴로 적으세요".to_string(),
        ProblemKind::BadSshTarget { got } => format!(
            "user@host 꼴(254자까지)이어야 하고 '-'나 '['로 시작하거나 '%'를 쓸 수 없습니다 \
             (지금 {})",
            py_str(got)
        ),
        ProblemKind::BadUnixUsers => "유닉스 사용자 이름 목록이어야 합니다".to_string(),
        ProblemKind::DuplicateUnixUsers => "같은 이름이 두 번 있습니다".to_string(),
        ProblemKind::BadParent { got } => format!(
            "같은 파일의 다른 장소 이름이어야 합니다 (지금 {})",
            py_str(got)
        ),
        ProblemKind::TwoMacs { ids } => format!(
            "kind = \"mac\" 장소는 하나만 둡니다 (지금 {})",
            ids.join(", ")
        ),
        ProblemKind::FileMissing => {
            "파일이 없습니다. `orch init`으로 기본 파일을 만들 수 있습니다".to_string()
        }
        ProblemKind::BadRubricName => "루브릭 파일 이름은 영문, 숫자, _, -만 씁니다".to_string(),
        ProblemKind::DefaultRubricMissing => {
            "파일이 없습니다. 판정 기본 루브릭이 필요합니다".to_string()
        }
        ProblemKind::SameModelOtherVendor {
            models, vendors, ..
        } => format!(
            "같은 모델({} / {})인데 vendor가 다릅니다({} / {}). 모델을 만든 회사 하나로 \
             맞추세요(§8.4)",
            models[0], models[1], vendors[0], vendors[1]
        ),
        ProblemKind::DirMissing => "폴더가 없습니다. `orch init`으로 만들 수 있습니다".to_string(),
        ProblemKind::Symlink => "심볼릭 링크는 쓸 수 없습니다".to_string(),
        ProblemKind::NotDir => "폴더가 아닙니다".to_string(),
        ProblemKind::NotOwned => "다른 사용자 소유입니다. 내 계정 소유여야 합니다".to_string(),
        ProblemKind::WritableByOthers => {
            "그룹이나 다른 사용자가 쓸 수 있습니다. chmod go-w 로 고치세요".to_string()
        }
        ProblemKind::CannotOpen { errno } => format!("열 수 없습니다 ({})", strerror(*errno)),
        ProblemKind::NotRegularFile => "일반 파일이 아닙니다".to_string(),
        ProblemKind::TooLarge { max_kib } => format!("너무 큽니다 ({max_kib}KiB 이하)"),
        ProblemKind::NotUtf8 => "UTF-8 글이 아닙니다".to_string(),
        ProblemKind::NoCrossVerifier { offering, model } => format!(
            "{offering}({model})와 모델이 다른 verify offering이 없습니다. 같은 모델의 판정은 \
             병합 조건(다른 모델의 PASS, 결정 3)을 채우지 못하니 roles.verify에 다른 모델을 \
             더하세요"
        ),
        other => panic!("no reference sentence for {other:?}"),
    };
    format!("{}{at}: {what}", p.file)
}

fn host_kinds() -> String {
    HostKind::ALL.map(HostKind::as_str).join(", ")
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// Sentences but for those about the one place of the worker limit, which the reference
/// refuses whatever it holds and the engine reads (GA-8).
fn but_the_worker_limit(mut v: Vec<String>) -> Vec<String> {
    v.retain(|line| !line.starts_with("policy.toml memory.max_workers: "));
    v
}

fn check(text: &str) -> (Option<Policy>, Vec<Problem>) {
    let mut problems = Vec::new();
    let policy = sc::read_toml(sc::POLICY, text, &mut problems)
        .map(|doc| sc::parse_policy(&doc, &mut problems));
    (policy, problems)
}

/// An alias and route bundle through the engine: the problems, how many came before
/// [`rt::resolve_offerings`], and what each step built.
struct Bundle {
    problems: Vec<Problem>,
    before_resolve: usize,
    entries: Vec<(&'static str, Vec<rt::RouteEntry>)>,
    aliases: rt::Aliases,
    offerings: Vec<(&'static str, Vec<Offering>)>,
}

fn bundle(aliases_text: &str, routes_text: &str) -> Bundle {
    let mut problems = Vec::new();
    let routes = sc::read_toml(sc::ROUTES, routes_text, &mut problems).expect("TOML");
    let aliases = sc::read_toml(sc::ALIASES, aliases_text, &mut problems).expect("TOML");
    let entries = rt::parse_routes(&routes, &mut problems);
    let aliases = rt::parse_aliases(&aliases, &mut problems);
    let before_resolve = problems.len();
    let offerings = rt::resolve_offerings(&entries, &aliases, &mut problems);
    Bundle {
        problems,
        before_resolve,
        entries,
        aliases,
        offerings,
    }
}

fn read_hosts(text: &str) -> (BTreeMap<String, HostConfig>, Vec<Problem>) {
    let mut problems = Vec::new();
    let doc = sc::read_toml(sc::HOSTS, text, &mut problems).expect("TOML");
    (hs::parse_hosts(&doc, &mut problems), problems)
}

fn hosts_json(hosts: &BTreeMap<String, HostConfig>) -> Value {
    let mut map = serde_json::Map::new();
    for (id, h) in hosts {
        map.insert(
            id.clone(),
            json!({
                "id": h.id,
                "kind": h.kind.as_str(),
                "enabled": h.enabled,
                "memory_gib_hint": h.memory_gib_hint,
                "r2_image": h.r2_image,
                "ssh_target": h.ssh_target,
                "provider": h.provider,
                "usd_per_hour": h.usd_per_hour,
                "spot": h.spot,
                "managed": h.managed,
                "parent": h.parent,
                "agy_worker_users": h.agy_worker_users,
            }),
        );
    }
    Value::Object(map)
}

fn policy_json(p: &Policy) -> Value {
    json!({
        "memory": { "mode": p.memory.mode.as_str() },
        "quota": {
            "aimd_enabled": p.quota.aimd_enabled,
            "reserve_at_90pct": p.quota.reserve_at_90pct,
            "human_reserve_pct": p.quota.human_reserve_pct,
        },
        "credits": {
            "allow_claude_overage_fallback": p.credits.allow_claude_overage_fallback,
            "allow_google_ai_credits": p.credits.allow_google_ai_credits,
        },
        "agy": { "login_homes": p.agy.login_homes },
        "merge_queue": {
            "backpressure_enabled": p.merge_queue.backpressure_enabled,
            "backpressure_threshold_min": p.merge_queue.backpressure_threshold_min,
        },
        "placement": {
            "transfer_time_to_gib_per_min": p.placement.transfer_time_to_gib_per_min,
            "mac_large_artifact_wait_max_min": p.placement.mac_large_artifact_wait_max_min,
        },
        "commander": { "soft_guard_mode": p.commander.soft_guard_mode.as_str() },
        "alerts": {
            "cost_usd_thresholds": p.alerts.cost_usd_thresholds,
            "webhook_url_keychain_ref": p.alerts.webhook_url_keychain_ref,
            "notify_on_goal_complete": p.alerts.notify_on_goal_complete,
        },
        "remote_control": { "enabled": p.remote_control.enabled },
        "ui": { "intent_enabled": p.ui.intent_enabled },
    })
}

#[test]
fn concurrency_keys_match_the_reference() {
    let all = cases("concurrency_keys");
    assert!(all.len() > 600);
    let banned = all.iter().filter(|c| c[1].as_bool() == Some(true)).count();
    assert!(
        banned > 100 && banned < all.len() - 100,
        "both answers are common ({banned} of {})",
        all.len()
    );
    for c in all {
        assert_eq!(
            sc::is_concurrency_key(s(&c[0])),
            c[1].as_bool().expect("bool"),
            "{c}"
        );
    }
}

#[test]
fn policy_files_match_the_reference() {
    let all = cases("policy");
    assert!(all.len() >= 1500);
    let mut seen = std::collections::BTreeSet::new();
    let mut clean = 0;
    for c in all {
        let text = s(&c["text"]);
        let (policy, problems) = check(text);
        let want = sorted(but_the_worker_limit(strings(&c["errors"])));
        let got = sorted(but_the_worker_limit(problems.iter().map(ko).collect()));
        assert_eq!(got, want, "{text}");
        let policy = policy.expect("the driver writes TOML both read");
        assert_eq!(policy_json(&policy), c["policy"], "{text}");
        seen.extend(problems.iter().map(|p| p.kind.code()));
        clean += usize::from(problems.is_empty());
    }
    // The cases reach every problem a policy file can have, and many files have none.
    for code in [
        "concurrency_key",
        "unknown_key",
        "wrong_type",
        "not_one_of",
        "not_between",
        "too_small",
        "not_positive_numbers",
        "not_rising",
        "url_not_keychain_item",
    ] {
        assert!(seen.contains(code), "no case has {code}");
    }
    assert!(clean > 100, "{clean} clean files");
}

#[test]
fn secret_scans_match_the_reference() {
    let all = cases("secrets");
    let mut found = 0;
    for c in all {
        let mut problems = Vec::new();
        sc::secret_scan(s(&c["name"]), s(&c["text"]), &mut problems);
        let want = strings(&c["errors"]);
        // One scan reports in text order, as the reference does.
        assert_eq!(problems.iter().map(ko).collect::<Vec<_>>(), want, "{c}");
        found += want.len();
    }
    assert!(found > 150, "{found} findings");
}

/// The reference's answer is a syntax problem.
fn reference_refuses(c: &Value) -> bool {
    let want = strings(&c["errors"]);
    c["policy"].is_null() && want.len() == 1 && want[0].starts_with("policy.toml: TOML 문법 오류: ")
}

#[test]
fn texts_tomllib_refuses_are_syntax_problems() {
    for c in cases("syntax") {
        let text = s(&c["text"]);
        assert!(reference_refuses(c), "the reference refuses {text:?}: {c}");
        engine_refuses(text);
    }
}

/// The engine reads TOML 1.0 on every Python, as `tomllib` does on the project's Python 3.12
/// (and `protected` does). `tomllib` reads TOML 1.1 from Python 3.15: run there, the
/// reference takes these texts, and the engine still refuses them.
#[test]
fn texts_only_toml_1_1_allows_are_syntax_problems() {
    let all = cases("toml_1_1");
    let reads = REFERENCE["tomllib_reads_toml_1_1"]
        .as_bool()
        .expect("a bool");
    for c in all {
        let text = s(&c["text"]);
        if reads {
            assert!(
                !c["policy"].is_null(),
                "tomllib of Python {} reads TOML 1.1, {text:?}: {c}",
                s(&REFERENCE["python"])
            );
        } else {
            assert!(reference_refuses(c), "the reference refuses {text:?}: {c}");
        }
        engine_refuses(text);
    }
}

/// The engine's answer is one syntax problem for the file.
fn engine_refuses(text: &str) {
    let (policy, problems) = check(text);
    assert!(policy.is_none(), "{text:?}");
    assert!(
        matches!(
            problems.as_slice(),
            [Problem {
                at: At::File,
                kind: ProblemKind::Syntax { .. },
                ..
            }]
        ),
        "{text:?}: {problems:?}"
    );
    assert_eq!(ko(&problems[0]), "policy.toml: TOML 문법 오류: ");
}

#[test]
fn departures_differ_from_the_reference_as_the_table_says() {
    let answers = cases("departures");
    assert_eq!(answers.len(), DEPARTURES.len());
    let ids: BTreeSet<&str> = WHY.iter().map(|r| r.0).collect();
    assert_eq!(ids.len(), WHY.len(), "each reason has its own id");
    // The integer bounds (GA-2, read again by `integers_read_up_to_i64_bounds`), the
    // Codex rows (GA-6) and the v5 policy rows (GA-7) are separate ids, each with all its
    // rows.
    let rows = |id: &str| DEPARTURES.iter().filter(|d| d.0 == id).count();
    assert_eq!((rows("GA-2"), rows("GA-6"), rows("GA-7")), (2, 6, 5));
    for ((id, file, text, engine), reference) in DEPARTURES.iter().zip(answers) {
        assert!(WHY.iter().any(|(w, _)| w == id), "{id} has a reason");
        assert_eq!(s(&reference["file"]), *file);
        assert_eq!(s(&reference["text"]), *text);
        let problems = if *file == sc::POLICY {
            check(text).1
        } else if *file == sc::HOSTS {
            read_hosts(text).1
        } else {
            bundle(s(&reference["aliases_text"]), s(&reference["routes_text"])).problems
        };
        let got = sorted(
            problems
                .iter()
                .map(|p| {
                    let at = match &p.at {
                        At::Key(k) => k.clone(),
                        other => format!("{other:?}"),
                    };
                    format!("{} {at} {}", p.file, p.kind.code())
                })
                .collect(),
        );
        let engine: Vec<String> = engine.iter().map(|x| (*x).to_string()).collect();
        assert_eq!(got, sorted(engine), "{id}: {text}");
        // The engine's answer in the reference's words is not the reference's answer. The
        // reference has no sentence for a non-finite value; its code stands in, so an engine
        // that went back to the reference's answer would fail here.
        let worded: Vec<String> = problems
            .iter()
            .map(|p| match p.kind {
                ProblemKind::NonFinite => format!("{} {:?}: non_finite", p.file, p.at),
                _ => ko(p),
            })
            .collect();
        assert_ne!(
            sorted(worded),
            sorted(strings(&reference["errors"])),
            "{id}: the reference answers {text:?} the same way"
        );
    }
}

fn joined_quoted(items: &[&str]) -> String {
    items
        .iter()
        .map(|a| format!("\"{a}\""))
        .collect::<Vec<_>>()
        .join(" 또는 ")
}

fn routes_json(entries: &[(&str, Vec<rt::RouteEntry>)]) -> Value {
    let mut map = serde_json::Map::new();
    for (role, items) in entries {
        let items: Vec<Value> = items
            .iter()
            .map(|e| {
                json!({
                    "role": e.role,
                    "index": e.index,
                    "harness": e.harness,
                    "route": e.route,
                    "model_alias": e.model_alias,
                    "effort": e.effort,
                })
            })
            .collect();
        map.insert((*role).to_string(), Value::Array(items));
    }
    Value::Object(map)
}

fn aliases_json(aliases: &rt::Aliases) -> Value {
    let mut map = serde_json::Map::new();
    for (harness, per) in aliases {
        let mut inner = serde_json::Map::new();
        for (name, a) in per {
            inner.insert(
                name.clone(),
                json!({ "model": a.model, "vendor": a.vendor }),
            );
        }
        map.insert(harness.clone(), Value::Object(inner));
    }
    Value::Object(map)
}

fn offering_json(o: &Offering) -> Value {
    json!({
        "id": o.id,
        "harness": o.harness,
        "route": o.route,
        "model_alias": o.model_alias,
        "model": o.model,
        "effort": o.effort,
        "model_vendor": o.model_vendor,
        "limit_owner": o.limit_owner,
    })
}

fn offerings_json(resolved: &[(&str, Vec<Offering>)]) -> Value {
    let mut map = serde_json::Map::new();
    for (role, items) in resolved {
        map.insert(
            (*role).to_string(),
            items.iter().map(offering_json).collect(),
        );
    }
    Value::Object(map)
}

/// Roles and their offerings as a list, so the order is compared too.
fn roles_list(roles: &[(&str, Vec<Offering>)]) -> Value {
    roles
        .iter()
        .map(|(role, items)| json!([role, items.iter().map(offering_json).collect::<Vec<_>>()]))
        .collect()
}

fn config_json(c: &ct::ControlConfig) -> Value {
    json!({
        "policy": policy_json(&c.policy),
        "routes": roles_list(&c.routes),
        "commander_routes": roles_list(&c.commander_routes),
        "hosts": hosts_json(&c.hosts),
        "aliases": aliases_json(&c.aliases),
        "rubrics": c.rubrics,
        "offerings": c.offerings().iter().map(|o| o.id.clone()).collect::<Vec<_>>(),
        "rubric_version": c.rubric_version(ct::DEFAULT_RUBRIC),
    })
}

/// A reference sentence with `tomllib`'s message cut: the engine carries another parser's.
fn without_syntax_message(line: &str) -> String {
    const SYNTAX: &str = ": TOML 문법 오류: ";
    line.find(SYNTAX).map_or_else(
        || line.to_string(),
        |i| line[..i + SYNTAX.len()].to_string(),
    )
}

/// Whether every offering is of one model and one vendor (GA-9).
fn one_model(config: &ct::ControlConfig) -> bool {
    config
        .offerings()
        .windows(2)
        .all(|o| o[0].model_vendor == o[1].model_vendor && same_model(&o[0].model, &o[1].model))
}

#[test]
fn bundles_match_the_reference() {
    let all = cases("bundles");
    assert!(all.len() >= 1500);
    let mut seen = std::collections::BTreeSet::new();
    let (mut built, mut refused_on_apply) = (0, 0);
    for c in all {
        let files = files_of(&c["files"]);
        let case = format!("{files:#?}");
        match ct::parse_control(&files) {
            Err(problems) => {
                let want: Vec<String> = strings(&c["errors"])
                    .iter()
                    .map(|e| without_syntax_message(e))
                    .collect();
                assert_eq!(
                    sorted(but_the_worker_limit(problems.iter().map(ko).collect())),
                    sorted(but_the_worker_limit(want)),
                    "{case}"
                );
                assert!(c["config"].is_null(), "{case}");
                seen.extend(problems.iter().map(|p| p.kind.code()));
            }
            Ok(config) => {
                let errors = strings(&c["errors"]);
                assert_eq!(
                    but_the_worker_limit(errors.clone()),
                    Vec::<String>::new(),
                    "{case}"
                );
                // Refused by the reference for the worker limit alone: it has no config.
                if !errors.is_empty() {
                    continue;
                }
                assert_eq!(config_json(&config), c["config"], "{case}");
                // Sorted files, so the pairs and roles come in the reference's order too.
                let problems = ct::apply_problems(&config);
                let mut want = strings(&c["apply"]);
                if one_model(&config) {
                    want.retain(|line| !line.contains("와 모델이 다른 verify offering이 없습니다"));
                }
                assert_eq!(problems.iter().map(ko).collect::<Vec<_>>(), want, "{case}");
                seen.extend(problems.iter().map(|p| p.kind.code()));
                built += 1;
                refused_on_apply += usize::from(!problems.is_empty());
            }
        }
    }
    for code in [
        "file_missing",
        "toml_syntax",
        "secret",
        "bad_rubric_name",
        "default_rubric_missing",
        "same_model_other_vendor",
        "no_cross_verifier",
    ] {
        assert!(seen.contains(code), "no case has {code}");
    }
    assert!(built > 500, "{built} configs built");
    assert!(
        refused_on_apply > 300 && refused_on_apply + 50 < built,
        "{refused_on_apply} of {built} refused on apply"
    );
    // A concurrency key named twice, by a quoted key and in its table, is one problem; two
    // different keys are two. The cases above compared both with the reference.
    for (policy, want) in [
        ("\"ui.workers\" = 1\n[ui]\nworkers = 2\n", 1),
        ("[ui]\nworkers = 2\nslots = 3\n", 2),
    ] {
        let c = all
            .iter()
            .find(|c| c["files"][sc::POLICY] == policy)
            .unwrap_or_else(|| panic!("the driver sends {policy:?}"));
        assert_eq!(strings(&c["errors"]).len(), want, "{c}");
    }
}

#[test]
fn aliases_and_routes_match_the_reference() {
    let all = cases("routes");
    assert!(all.len() >= 1500);
    let mut seen = std::collections::BTreeSet::new();
    let mut clean = 0;
    let mut resolved_cases = 0;
    for c in all {
        let (aliases_text, routes_text) = (s(&c["aliases_text"]), s(&c["routes_text"]));
        let b = bundle(aliases_text, routes_text);
        let case = format!("aliases.toml:\n{aliases_text}\nroutes.toml:\n{routes_text}");
        assert_eq!(
            sorted(b.problems.iter().map(ko).collect()),
            sorted(strings(&c["errors"])),
            "{case}"
        );
        assert_eq!(routes_json(&b.entries), c["entries"], "{case}");
        assert_eq!(aliases_json(&b.aliases), c["aliases"], "{case}");
        // The reference raises when an alias is missing or empty, so it has offerings only
        // when resolving found nothing to report.
        if b.problems.len() == b.before_resolve {
            assert_eq!(offerings_json(&b.offerings), c["offerings"], "{case}");
            resolved_cases += 1;
        } else {
            assert!(c["offerings"].is_null(), "{case}");
        }
        seen.extend(b.problems.iter().map(|p| p.kind.code()));
        clean += usize::from(b.problems.is_empty());
    }
    for code in [
        "concurrency_key",
        "unknown_key",
        "wrong_type",
        "missing",
        "unknown_harness",
        "bad_alias_name",
        "wrong_vendor",
        "bad_model_name",
        "missing_role",
        "empty_offerings",
        "duplicate_offering",
        "api_route",
        "unknown_route",
        "route_harness",
        "unknown_effort",
        "alias_missing",
        "alias_model_empty",
    ] {
        assert!(seen.contains(code), "no case has {code}");
    }
    assert!(clean > 100, "{clean} clean bundles");
    assert!(resolved_cases > clean, "{resolved_cases} resolved");
}

#[test]
fn effort_levels_and_tables_are_the_references() {
    let r = &REFERENCE["tables"];
    // GA-6: Codex, off in the reference, is on; everything else is the reference's.
    let off: Vec<String> = r["off_harnesses"]
        .as_object()
        .expect("a map")
        .keys()
        .cloned()
        .collect();
    assert_eq!(off, ["codex"]);
    assert_eq!([strings(&r["harnesses"]), off].concat(), rt::HARNESSES);
    assert_eq!(
        [strings(&r["vendors"]), vec!["openai".to_string()]].concat(),
        rt::VENDORS
    );
    assert_eq!(rt::efforts("codex"), rt::CODEX_EFFORTS);
    assert_eq!(rt::harness_vendors("codex"), ["openai"]);
    assert_eq!(
        rt::HARNESSES.map(rt::effort_required),
        [false, false, true],
        "{:?}",
        rt::HARNESSES
    );
    assert_eq!(
        strings(&r["api_routes"]),
        sorted(rt::API_ROUTES.map(String::from).to_vec())
    );
    assert_eq!(strings(&r["role_names"]), rt::ROLE_NAMES);
    assert_eq!(strings(&r["commander_roles"]), rt::COMMANDER_ROLES);
    for h in without_codex(&rt::HARNESSES) {
        assert_eq!(strings(&r["efforts"][h]), rt::efforts(h), "{h}");
        assert_eq!(
            strings(&r["harness_vendors"][h]),
            rt::harness_vendors(h),
            "{h}"
        );
    }
    let (codex, routes): (Vec<_>, Vec<_>) =
        rt::ROUTE_TABLE.into_iter().partition(|r| r.1 == "codex");
    let routes: Vec<Value> = routes.iter().map(|(n, h, o)| json!([n, h, o])).collect();
    assert_eq!(r["route_table"], Value::Array(routes));
    assert_eq!(codex, [("codex_chatgpt", "codex", "openai:subscription")]);
    let kinds: Vec<&str> = HostKind::ALL.map(HostKind::as_str).to_vec();
    assert_eq!(strings(&r["host_kinds"]), kinds);
    for kind in HostKind::ALL {
        assert_eq!(
            strings(&r["host_keys"][kind.as_str()]),
            kind.keys(),
            "{kind:?}"
        );
    }
}

#[test]
fn hosts_match_the_reference() {
    let all = cases("hosts");
    assert!(all.len() >= 1500);
    let mut seen = std::collections::BTreeSet::new();
    let (mut clean, mut places) = (0, 0);
    for c in all {
        let text = s(&c["text"]);
        let (hosts, problems) = read_hosts(text);
        assert_eq!(
            sorted(problems.iter().map(ko).collect()),
            sorted(strings(&c["errors"])),
            "{text}"
        );
        assert_eq!(hosts_json(&hosts), c["hosts"], "{text}");
        seen.extend(problems.iter().map(|p| p.kind.code()));
        clean += usize::from(problems.is_empty() && !hosts.is_empty());
        places += hosts.len();
    }
    for code in [
        "concurrency_key",
        "unknown_key",
        "wrong_type",
        "bad_host_name",
        "host_kind_missing",
        "unknown_host_kind",
        "not_positive",
        "negative",
        "image_missing",
        "bad_image",
        "ssh_target_missing",
        "bad_ssh_target",
        "bad_unix_users",
        "duplicate_unix_users",
        "bad_parent",
        "two_macs",
    ] {
        assert!(seen.contains(code), "no case has {code}");
    }
    assert!(clean > 100, "{clean} clean files with places");
    assert!(places > 1000, "{places} places read");
}

fn files_of(v: &Value) -> Files {
    v.as_object()
        .expect("files")
        .iter()
        .map(|(name, text)| (name.clone(), s(text).to_string()))
        .collect()
}

#[test]
fn diffs_and_hashes_match_the_reference() {
    let all = cases("diffs");
    assert!(all.len() >= 850);
    let (mut shown, mut changed_unseen, mut autojunk) = (0, 0, 0);
    for c in all {
        let current = files_of(&c["current"]);
        let applied = (!c["applied"].is_null()).then(|| files_of(&c["applied"]));
        let case = format!("{applied:#?}\n->\n{current:#?}");
        let diff = sn::diff(applied.as_ref(), &current);
        assert_eq!(diff, s(&c["diff"]), "{case}");
        assert_eq!(sn::bundle_hash(&current), s(&c["hash_current"]), "{case}");
        if let Some(a) = &applied {
            assert_eq!(sn::bundle_hash(a), s(&c["hash_applied"]), "{case}");
        }
        shown += usize::from(!diff.is_empty());
        changed_unseen += usize::from(diff.is_empty() && applied.as_ref() != Some(&current));
        autojunk += usize::from(c["autojunk_matters"] == json!(true));
    }
    assert!(shown > 600, "{shown} diffs shown");
    // Line breaks only, or an empty file added: no diff, a new hash.
    assert!(changed_unseen >= 5, "{changed_unseen} changes with no diff");
    assert!(
        autojunk >= 20,
        "{autojunk} cases where difflib's autojunk changes the diff"
    );
}

/// The C library's message for `errno`, as Python's `OSError.strerror` gives it.
fn strerror(errno: i32) -> String {
    let text = std::io::Error::from_raw_os_error(errno).to_string();
    text.rsplit_once(" (os error ")
        .map_or_else(|| text.clone(), |(message, _)| message.to_string())
}

/// The Python exception class the reference raises for `e`.
fn py_error_name(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotADirectory => "NotADirectoryError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        _ => "OSError",
    }
}

const GOOD_FOLDER: [(&str, &str); 6] = [
    (sc::POLICY, ""),
    // Written by folder_routes.
    (sc::ROUTES, ""),
    (sc::HOSTS, "[hosts.mac]\nkind = \"mac\"\n"),
    (
        sc::ALIASES,
        "[harness.claude.opus]\nmodel = \"claude-opus-5-5\"\nvendor = \"anthropic\"\n\
         [harness.agy.gpro]\nmodel = \"gemini-3-pro\"\nvendor = \"google\"\n",
    ),
    ("rubrics/default.md", "판정 기준\n"),
    ("rubrics/strict.md", "더 엄격하게\n"),
];

/// `routes.toml` with one offering a role, `verify_model` for verify.
fn folder_routes(verify: &str) -> String {
    rt::ROLE_NAMES
        .iter()
        .map(|role| {
            let (harness, route, model) = if *role == "verify" && verify == "gpro" {
                ("agy", "google_plan", "gpro")
            } else {
                ("claude", "claude_plan", "opus")
            };
            format!(
                "[roles.{role}]\nofferings = [{{ harness = \"{harness}\", route = \"{route}\", model = \"{model}\" }}]\n"
            )
        })
        .collect()
}

/// One control folder the test makes, read as `other_owner` or as its owner.
struct Folder {
    name: &'static str,
    path: PathBuf,
    other_owner: bool,
    last: Option<Files>,
}

/// Puts every mode the test took away back, so the temporary folder can be removed.
struct Restore(Vec<PathBuf>);

impl Drop for Restore {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        for path in &self.0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
        }
    }
}

fn put(path: &Path, bytes: impl AsRef<[u8]>, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, bytes).expect("write a test file");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn make_dir(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(path).expect("make a test folder");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

/// A folder the schema and the apply checks take; its files.
fn good_folder(dir: &Path) -> Files {
    make_dir(dir, 0o755);
    make_dir(&dir.join("rubrics"), 0o755);
    let mut files = Files::new();
    for (name, text) in GOOD_FOLDER {
        let text = if name == sc::ROUTES {
            folder_routes("gpro")
        } else {
            text.to_string()
        };
        put(&dir.join(name), &text, 0o644);
        files.insert(name.to_string(), text);
    }
    files
}

fn folders(root: &Path, restore: &mut Restore) -> Vec<Folder> {
    use std::os::unix::fs::symlink;
    let mut out = Vec::new();
    let mut add = |name: &'static str, path: PathBuf, other_owner: bool, last: Option<Files>| {
        out.push(Folder {
            name,
            path,
            other_owner,
            last,
        });
    };
    let good = root.join("good");
    let files = good_folder(&good);
    for (name, bytes) in [
        ("commander.toml", "x = 1\n"),
        (".DS_Store", ""),
        ("policy.toml~", ""),
    ] {
        put(&good.join(name), bytes, 0o644);
    }
    make_dir(&good.join("notes"), 0o755);
    put(&good.join("rubrics/.hidden.md"), "", 0o644);
    put(&good.join("rubrics/readme.txt"), "", 0o644);
    make_dir(&good.join("rubrics/old"), 0o755);
    add("good", good.clone(), false, None);
    add(
        "good, the same applied",
        good.clone(),
        false,
        Some(files.clone()),
    );
    let mut older = files.clone();
    older.insert(sc::POLICY.into(), "# 예전 정책\n".into());
    older.insert("rubrics/gone.md".into(), "지운 루브릭\n".into());
    older.remove("rubrics/strict.md");
    add("good, another applied", good.clone(), false, Some(older));
    add("good, another user's", good.clone(), true, None);
    add("missing", root.join("missing"), false, None);
    add(
        "missing, untidy path",
        root.join("./missing//"),
        false,
        None,
    );
    // pathlib keeps a leading `//` (POSIX leaves its meaning to the system) and makes three
    // or more one `/`: the folder's name in the problem is the same.
    let missing = root.join("missing");
    let missing = missing.to_str().expect("a UTF-8 temporary path");
    add(
        "missing, from //",
        format!("/{missing}").into(),
        false,
        None,
    );
    add(
        "missing, from ///",
        format!("//{missing}").into(),
        false,
        None,
    );
    add("through a file", good.join("policy.toml/sub"), false, None);
    put(&root.join("plain"), "", 0o644);
    add("a file", root.join("plain"), false, None);
    symlink(&good, root.join("link")).expect("symlink");
    add("a link", root.join("link"), false, None);
    // A trailing `/` or `/.` names the same path: the link, the file and the folder still.
    add("a link, then /", root.join("link/"), false, None);
    add("a link, then /.", root.join("link/."), false, None);
    add("a file, then /", root.join("plain/"), false, None);
    add("a file, then /.", root.join("plain/."), false, None);
    add("good, then /", root.join("good/"), false, None);
    add("good, then /.", root.join("good/."), false, None);

    let loose = root.join("loose");
    good_folder(&loose);
    make_dir(&loose, 0o775);
    add("writable folder", loose, false, None);
    let loose = root.join("loose-files");
    good_folder(&loose);
    put(&loose.join(sc::POLICY), "", 0o666);
    put(&loose.join(sc::ALIASES), "", 0o620);
    make_dir(&loose.join("rubrics"), 0o757);
    add("writable files", loose, false, None);

    let linked = root.join("links-inside");
    good_folder(&linked);
    std::fs::remove_file(linked.join(sc::POLICY)).expect("rm");
    symlink(good.join(sc::POLICY), linked.join(sc::POLICY)).expect("symlink");
    std::fs::remove_file(linked.join("rubrics/default.md")).expect("rm");
    symlink(
        good.join("rubrics/default.md"),
        linked.join("rubrics/default.md"),
    )
    .expect("symlink");
    // Links to what would otherwise be ignored are refused too.
    symlink(good.join("notes"), linked.join("notes")).expect("symlink");
    symlink(
        good.join("rubrics/readme.txt"),
        linked.join("rubrics/readme.txt"),
    )
    .expect("symlink");
    add("links inside", linked, false, None);
    let linked = root.join("rubrics-link");
    good_folder(&linked);
    std::fs::remove_dir_all(linked.join("rubrics")).expect("rm");
    symlink(good.join("rubrics"), linked.join("rubrics")).expect("symlink");
    add("rubrics a link", linked, false, None);
    let odd = root.join("rubrics-file");
    good_folder(&odd);
    std::fs::remove_dir_all(odd.join("rubrics")).expect("rm");
    put(&odd.join("rubrics"), "", 0o644);
    add("rubrics a file", odd, false, None);

    let odd = root.join("specials");
    good_folder(&odd);
    std::fs::remove_file(odd.join(sc::ROUTES)).expect("rm");
    let made = Command::new("mkfifo")
        .arg(odd.join(sc::ROUTES))
        .status()
        .expect("mkfifo runs");
    assert!(made.success());
    std::fs::remove_file(odd.join(sc::HOSTS)).expect("rm");
    make_dir(&odd.join(sc::HOSTS), 0o755);
    add("a FIFO and a folder for files", odd, false, None);
    let odd = root.join("sizes");
    good_folder(&odd);
    let limit = usize::try_from(sn::MAX_FILE_BYTES).expect("small");
    put(&odd.join(sc::ALIASES), "#".repeat(limit + 1), 0o644);
    put(&odd.join("rubrics/default.md"), "a".repeat(limit), 0o644);
    add("sizes", odd, false, None);
    let odd = root.join("encodings");
    good_folder(&odd);
    put(&odd.join(sc::POLICY), b"\xff\xfe", 0o644);
    put(&odd.join("rubrics/strict.md"), b"x\xed\xa0\x80", 0o644);
    put(&odd.join("rubrics/bom.md"), "\u{feff}# 기준\n", 0o644);
    add("encodings", odd, false, None);
    let odd = root.join("unreadable");
    good_folder(&odd);
    put(&odd.join(sc::ROUTES), "", 0o000);
    restore.0.push(odd.join(sc::ROUTES));
    add("an unreadable file", odd, false, None);

    let empty = root.join("empty");
    make_dir(&empty, 0o755);
    add("empty", empty, false, None);
    let named = root.join("rubric-name");
    good_folder(&named);
    put(&named.join("rubrics/한글 이름.md"), "x\n", 0o644);
    add("a rubric name the schema refuses", named, false, None);
    let same = root.join("same-model");
    good_folder(&same);
    // Another model is in use, so this is not the setup of GA-9.
    let commander = "[roles.command]\nofferings = [{ harness = \"agy\", \
         route = \"google_plan\", model = \"gpro\" }]\n";
    put(
        &same.join(sc::ROUTES),
        folder_routes("opus") + commander,
        0o644,
    );
    add("no verifier of another model", same, false, None);

    let fresh = root.join("templates");
    make_dir(&fresh, 0o700);
    make_dir(&fresh.join("rubrics"), 0o700);
    init::write_templates(&fresh).expect("the templates");
    add("the templates orch init writes", fresh, false, None);

    let shut = root.join("unlistable");
    good_folder(&shut);
    make_dir(&shut, 0o300);
    restore.0.push(shut.clone());
    add("a folder that cannot be listed", shut, false, None);
    let shut = root.join("rubrics-unlistable");
    good_folder(&shut);
    make_dir(&shut.join("rubrics"), 0o300);
    restore.0.push(shut.join("rubrics"));
    add("rubrics that cannot be listed", shut, false, None);
    out
}

#[test]
fn folders_match_the_reference() {
    use std::os::unix::fs::MetadataExt as _;
    let root = tempfile::tempdir().expect("a temporary folder");
    let mut restore = Restore(Vec::new());
    let folders = folders(root.path(), &mut restore);
    let input: Vec<Value> = folders
        .iter()
        .map(|f| json!({ "path": f.path, "other_owner": f.other_owner, "last": f.last }))
        .collect();
    let answer = run_driver(&json!({ "folders": input }));
    let answers = answer["folders"].as_array().expect("folders");
    assert_eq!(answers.len(), folders.len());
    let uid = std::fs::metadata(root.path()).expect("stat").uid();
    let mut seen = std::collections::BTreeSet::new();
    let mut planned = 0;
    for (f, want) in folders.iter().zip(answers) {
        let case = f.name;
        let owner = if f.other_owner { uid + 1 } else { uid };
        let bundle = match (
            sn::read_bundle_owned_by(&f.path, owner),
            want["raised"].as_str(),
        ) {
            (Err(e), Some(name)) => {
                assert_eq!(py_error_name(&e), name, "{case}: {e}");
                seen.insert("raised");
                continue;
            }
            (Ok(bundle), None) => bundle,
            (got, _) => panic!("{case}: engine {got:?}, reference {want}"),
        };
        assert_eq!(bundle.files, files_of(&want["files"]), "{case}");
        assert_eq!(bundle.ignored, strings(&want["ignored"]), "{case}");
        let problems: Vec<String> = bundle.problems.iter().map(ko).collect();
        assert_eq!(problems, strings(&want["errors"]), "{case}");
        seen.extend(bundle.problems.iter().map(|p| p.kind.code()));
        let apply = &want["apply"];
        match sn::plan_apply(bundle, f.last.as_ref()) {
            Err(problems) => {
                let want: Vec<String> = strings(&apply["refused"])
                    .iter()
                    .map(|e| without_syntax_message(e))
                    .collect();
                assert_eq!(
                    sorted(problems.iter().map(ko).collect()),
                    sorted(want),
                    "{case}"
                );
                seen.extend(problems.iter().map(|p| p.kind.code()));
            }
            Ok(plan) => {
                assert!(apply["refused"].is_null(), "{case}: {apply}");
                assert_eq!(config_json(&plan.config), apply["config"], "{case}");
                assert_eq!(plan.files, files_of(&apply["files"]), "{case}");
                assert_eq!(plan.hash, s(&apply["hash"]), "{case}");
                assert_eq!(plan.diff_text, s(&apply["diff"]), "{case}");
                assert_eq!(json!(plan.changed), apply["changed"], "{case}");
                assert_eq!(plan.ignored, strings(&apply["ignored"]), "{case}");
                planned += 1;
            }
        }
    }
    assert_eq!(
        planned, 5,
        "the good folder against no, the same and another snapshot, and named with / and /."
    );
    let mut must = vec![
        "dir_missing",
        "symlink",
        "not_dir",
        "not_owned",
        "writable_by_others",
        "not_regular_file",
        "too_large",
        "not_utf8",
        "file_missing",
        "bad_rubric_name",
        "no_cross_verifier",
    ];
    // Root opens and lists what its mode refuses to others.
    if uid != 0 {
        must.extend(["cannot_open", "raised"]);
    }
    for code in must {
        assert!(seen.contains(code), "no case has {code}");
    }
    // prepare_apply is read_bundle, then plan_apply.
    let plan = sn::prepare_apply(&root.path().join("good"), None).expect("a plan");
    assert_eq!(plan.hash, sn::bundle_hash(&plan.files));
    assert!(matches!(
        sn::prepare_apply(&root.path().join("missing"), None),
        Err(sn::ApplyError::Refused(_))
    ));
    assert!(matches!(
        sn::prepare_apply(&root.path().join("good/policy.toml/sub"), None),
        Err(sn::ApplyError::Io(_))
    ));
}

/// A list of the engine's harnesses or routes as the reference has it: without Codex (GA-6).
fn without_codex<'a>(list: &[&'a str]) -> Vec<&'a str> {
    list.iter()
        .copied()
        .filter(|x| !matches!(*x, "codex" | "codex_chatgpt"))
        .collect()
}

/// The folders of [`applies_match_the_reference`]: the good folder with `edits` (a file name
/// to its new text) applied.
fn apply_folder(dir: &Path, edits: &[(&str, &str)]) {
    good_folder(dir);
    for (name, text) in edits {
        put(&dir.join(name), text, 0o644);
    }
}

/// Places of every kind, out of id order, with the values the reference turns into floats or
/// nothing (`8`, `0`, `""`).
const HOSTS_FIRST: &str = "\
[hosts.zz]\nkind = \"docker_local\"\nenabled = true\nmemory_gib_hint = 8\nr2_image = \"checks:1\"\n\
[hosts.mac]\nkind = \"mac\"\n\
[hosts.aa]\nkind = \"ssh_vm\"\nssh_target = \"ci@build-1\"\nmemory_gib_hint = 0.5\n\
usd_per_hour = 0\nprovider = \"\"\nspot = true\nparent = \"\"\nagy_worker_users = [\"w1\", \"w2\"]\n";
const HOSTS_SECOND: &str = "\
[hosts.mac]\nkind = \"mac\"\nenabled = false\n\
[hosts.bb]\nkind = \"docker_remote\"\nssh_target = \"ops@r2\"\nr2_image = \"r2:2\"\n\
managed = true\nusd_per_hour = 1.25\nprovider = \"cloud\"\n\
[hosts.zz]\nkind = \"docker_local\"\nr2_image = \"checks:2\"\n";

fn apply_answer(got: Result<Applied, ApplyFailure>) -> Value {
    match got {
        Ok(Applied::Unchanged { hash }) => json!({"changed": false, "hash": hash}),
        Ok(Applied::Recorded { snapshot_id, hash }) => {
            json!({"changed": true, "snapshot_id": snapshot_id, "hash": hash})
        }
        Err(ApplyFailure::Refused(_)) => json!({"refused": true}),
        Err(ApplyFailure::Stale { .. }) => json!({"stale": true}),
        Err(e) => panic!("apply failed: {e}"),
    }
}

/// Applies of folders that change offerings and places, take them back, are refused or go
/// stale, run here and through the reference on new databases; each step's answer and every
/// row of the tables an apply writes must be the same, row order included.
#[test]
fn applies_match_the_reference() {
    let root = tempfile::tempdir().expect("a temp dir");
    let aliases = GOOD_FOLDER
        .iter()
        .find(|(name, _)| *name == sc::ALIASES)
        .map(|(_, text)| *text)
        .expect("aliases");
    let opus_moved = aliases.replace("claude-opus-5-5", "claude-opus-5-6");
    let with_sonnet = format!(
        "{aliases}[harness.claude.sonnet]\nmodel = \"claude-sonnet-5-5\"\nvendor = \"anthropic\"\n"
    );
    let sonnet_verifies = folder_routes("opus").replace(
        "[roles.verify]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }]",
        "[roles.verify]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"sonnet\", effort = \"high\" }]",
    );
    assert!(sonnet_verifies.contains("sonnet"));
    // Every role but chore: refused for the missing role, not for its syntax.
    let no_chore: String = folder_routes("gpro")
        .split_inclusive("[roles.")
        .filter(|table| !table.starts_with("chore]"))
        .collect::<String>()
        .trim_end_matches("[roles.")
        .to_string();
    assert!(!no_chore.contains("chore") && toml::from_str::<toml::Table>(&no_chore).is_ok());
    let folders: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("first", vec![(sc::HOSTS, HOSTS_FIRST)]),
        (
            "second",
            vec![
                (sc::HOSTS, HOSTS_SECOND),
                (sc::ALIASES, &opus_moved),
                ("rubrics/strict.md", "더 엄격하게, 한 번 더\n"),
            ],
        ),
        ("refused", vec![(sc::ROUTES, &no_chore)]),
        (
            "sonnet",
            vec![(sc::ALIASES, &with_sonnet), (sc::ROUTES, &sonnet_verifies)],
        ),
    ];
    for (name, edits) in &folders {
        apply_folder(&root.path().join(name), edits);
    }
    // (folder, whether to send a hash that is not the plan's, time)
    let steps = [
        ("first", true, 100.25),
        ("first", false, 101.5),
        ("first", false, 102.75),
        ("second", false, 104.0),
        ("refused", false, 105.125),
        ("sonnet", false, 106.0),
        ("first", false, 107.5),
    ];
    let stale = "0".repeat(64);

    let here = root.path().join("rust.db");
    let mut conn = orch_store::open(&here).expect("open");
    orch_store::migrate(&mut conn).expect("migrate");
    let got: Vec<Value> = steps
        .iter()
        .map(|(name, wrong, now)| {
            let dir = root.path().join(name);
            let hash = match ap::plan(&conn, &dir) {
                Ok(plan) if !wrong => plan.hash,
                _ => stale.clone(),
            };
            apply_answer(ap::apply(&mut conn, &dir, &hash, *now))
        })
        .collect();
    drop(conn);

    let there = root.path().join("python.db");
    let given = json!({"applies": {
        "db": there,
        "steps": steps.iter().map(|(name, wrong, now)| json!({
            "path": root.path().join(name),
            "hash": if *wrong { Some(&stale) } else { None },
            "now": now,
        })).collect::<Vec<_>>(),
    }});
    let want = run_driver(&given);
    assert_eq!(
        Value::Array(got.clone()),
        want["applies"],
        "each step's answer"
    );
    let shapes: Vec<&str> = got
        .iter()
        .map(|a| {
            if a["stale"] == true {
                "stale"
            } else if a["refused"] == true {
                "refused"
            } else if a["changed"] == true {
                "recorded"
            } else {
                "unchanged"
            }
        })
        .collect();
    assert_eq!(
        shapes,
        [
            "stale",
            "recorded",
            "unchanged",
            "recorded",
            "refused",
            "recorded",
            "recorded"
        ]
    );

    let a = run_driver(&json!({"dump": here}))["dump"].clone();
    let b = run_driver(&json!({"dump": there}))["dump"].clone();
    for table in [
        "policy_snapshots",
        "offerings",
        "hosts",
        "events",
        "id_counters",
    ] {
        assert_eq!(a[table], b[table], "table {table}");
    }
    let hosts: Vec<&str> = a["hosts"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| s(&r[0]))
        .collect();
    assert_eq!(
        hosts,
        ["zz", "mac", "aa", "bb"],
        "first written in the files' order"
    );
    assert_eq!(a["events"].as_array().map(Vec::len), Some(4));
}

/// The templates and what `orch init` writes of them into a control folder that already holds
/// a file of the person's, a link, and a folder where a template goes: the same list, the same
/// texts but those of [`TEMPLATE_DEPARTURES`], the same files written and kept, with the same
/// modes and the bytes of each side's text.
#[test]
fn templates_are_the_references_and_written_alike() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let root = tempfile::tempdir().expect("a temp dir");
    let prepare = |name: &str| {
        let control = root.path().join(name);
        make_dir(&control.join("rubrics"), 0o700);
        put(&control.join(sc::POLICY), "# 내 정책\n", 0o644);
        symlink(root.path().join("nowhere"), control.join(sc::HOSTS)).expect("a link");
        make_dir(&control.join(sc::ALIASES), 0o700);
        control
    };
    let (here, there) = (prepare("here"), prepare("there"));
    let got = init::write_templates(&here).expect("written");
    let want = run_driver(&json!({ "templates": there }))["templates"].clone();

    assert_eq!(json!(init::TEMPLATE_FILES), want["files"]);
    let departs = |name: &str| TEMPLATE_DEPARTURES.iter().any(|d| d.1 == name);
    let why: BTreeMap<&str, &str> = TEMPLATE_DEPARTURES.iter().map(|d| (d.1, d.0)).collect();
    assert_eq!(
        why,
        BTreeMap::from([
            (sc::ROUTES, "GA-6"),
            (sc::ALIASES, "GA-6"),
            (sc::POLICY, "GA-7"),
            (RUBRIC, "GA-10")
        ])
    );
    for (id, _) in TEMPLATE_DEPARTURES {
        assert!(WHY.iter().any(|(w, _)| w == id), "{id} has a reason");
    }
    for name in init::TEMPLATE_FILES {
        let (ours, theirs) = (init::template_text(name), want["texts"][name].as_str());
        assert!(theirs.is_some(), "{name}");
        if departs(name) {
            assert_ne!(ours, theirs, "{name} departs");
        } else {
            assert_eq!(ours, theirs, "{name}");
        }
    }
    let names: Vec<String> = got
        .written
        .iter()
        .map(|p| {
            p.strip_prefix(&here)
                .expect("inside")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(json!(names), want["written"]);
    assert_eq!(names, ["routes.toml", "rubrics/default.md"]);
    assert_eq!(
        got.kept,
        [sc::POLICY, sc::HOSTS, sc::ALIASES].map(|n| here.join(n))
    );
    for name in init::TEMPLATE_FILES {
        let (a, b) = (here.join(name), there.join(name));
        let (ma, mb) = (
            std::fs::symlink_metadata(&a).expect("there"),
            std::fs::symlink_metadata(&b).expect("there"),
        );
        assert_eq!(ma.file_type(), mb.file_type(), "{name}");
        assert_eq!(ma.permissions().mode(), mb.permissions().mode(), "{name}");
        // A departing template each side wrote holds that side's text; anything else, a
        // file of the person's kept in place of one included, is the same on both sides.
        if ma.is_file() && departs(name) && got.written.contains(&a) {
            let (ours, theirs) = (std::fs::read_to_string(&a), std::fs::read_to_string(&b));
            assert_eq!(ours.ok().as_deref(), init::template_text(name), "{name}");
            assert_eq!(
                theirs.ok().as_deref(),
                want["texts"][name].as_str(),
                "{name}"
            );
        } else if ma.is_file() {
            assert_eq!(std::fs::read(&a).ok(), std::fs::read(&b).ok(), "{name}");
        }
    }
    assert!(!root.path().join("nowhere").exists());
}

/// Both read an integer within i64 alike; past either bound the reference reads it and the
/// engine refuses the text (GA-2).
#[test]
fn integers_read_up_to_i64_bounds() {
    let bounds = cases("bounds");
    assert_eq!(bounds.len(), 2);
    for (c, (text, want)) in bounds
        .iter()
        .zip([(I64_MAX, i64::MAX), (I64_MIN, i64::MIN)])
    {
        assert_eq!(s(&c["text"]), text);
        let (policy, problems) = check(text);
        let policy = policy.expect("the engine reads an i64");
        assert_eq!(
            sorted(problems.iter().map(ko).collect()),
            sorted(strings(&c["errors"])),
            "{text}"
        );
        assert_eq!(policy_json(&policy), c["policy"], "{text}");
        if want == i64::MAX {
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(policy.merge_queue.backpressure_threshold_min, want);
        }
    }
    let past: Vec<&Value> = DEPARTURES
        .iter()
        .zip(cases("departures"))
        .filter(|(d, _)| d.0 == "GA-2")
        .map(|(_, reference)| reference)
        .collect();
    assert_eq!(past.len(), 2);
    // Past i64::MAX the reference takes the value with no problem; past i64::MIN it reads
    // it and finds it too small.
    assert_eq!(s(&past[0]["text"]), PAST_MAX);
    assert!(strings(&past[0]["errors"]).is_empty(), "{}", past[0]);
    assert_eq!(s(&past[1]["text"]), PAST_MIN);
    assert_eq!(
        strings(&past[1]["errors"]),
        [
            "policy.toml merge_queue.backpressure_threshold_min: 1 이상이어야 합니다 \
          (지금 -9223372036854775809)"
        ]
    );
}

/// The engine's secret scan is the redaction port's `find`, so it finds what that port
/// finds and the reference's patterns miss (GA-3, GA-4): one problem on the line, where the
/// reference finds none.
#[test]
fn secret_scan_departures_are_the_redaction_ports() {
    let answers = cases("secret_departures");
    let ours = secret_departures();
    assert_eq!(answers.len(), ours.len());
    for ((id, text, kind), reference) in ours.into_iter().zip(answers) {
        assert!(WHY.iter().any(|(w, _)| *w == id), "{id} has a reason");
        assert_eq!(s(&reference["text"]), text);
        assert!(
            strings(&reference["errors"]).is_empty(),
            "{id}: {reference}"
        );
        let mut problems = Vec::new();
        sc::secret_scan(sc::POLICY, &text, &mut problems);
        let line = text.lines().position(|l| l.starts_with('#')).unwrap() + 1;
        assert_eq!(
            problems,
            [Problem {
                file: sc::POLICY.into(),
                at: At::Line(line),
                kind: ProblemKind::Secret { kind },
            }],
            "{id}"
        );
    }
}

/// The whole-bundle checks find what the router's `same_model` finds (GA-5): the reference
/// takes the bundle, and the engine refuses it on apply with the problems the table gives.
#[test]
fn bundle_departures_are_the_routers() {
    let answers = cases("bundle_departures");
    let ours = bundle_departures();
    assert_eq!(answers.len(), ours.len());
    for ((id, files, engine), reference) in ours.into_iter().zip(answers) {
        assert!(WHY.iter().any(|(w, _)| *w == id), "{id} has a reason");
        assert_eq!(reference["errors"], json!([]), "{id}: {reference}");
        assert_eq!(reference["apply"], json!([]), "{id}: {reference}");
        let config = ct::parse_control(&files).expect("the schema takes the bundle");
        assert_eq!(config_json(&config), reference["config"], "{id}");
        let got = sorted(
            ct::apply_problems(&config)
                .iter()
                .map(|p| {
                    let at = match &p.at {
                        At::Key(k) => k.clone(),
                        other => format!("{other:?}"),
                    };
                    format!("{} {at} {}", p.file, p.kind.code())
                })
                .collect(),
        );
        assert_eq!(
            got,
            sorted(engine.iter().map(|x| (*x).to_string()).collect()),
            "{id}"
        );
    }
}
