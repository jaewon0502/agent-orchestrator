//! Parity of `orch_engine::policy::schema` with the frozen Python reference
//! (`src/orch/control/schema.py`): concurrency-key names, one `policy.toml` through the
//! checks a bundle's file gets, the secret scan, and texts `tomllib` refuses or only TOML 1.1
//! allows.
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
//! file.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use orch_engine::policy::schema::{self as sc, At, Number, Policy, Problem, ProblemKind, Type};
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
];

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

/// The cases: id, `policy.toml` text, the engine's problems as `<file> <where> <code>`.
const DEPARTURES: &[(&str, &str, &[&str])] = &[
    (
        "GA-1",
        "[placement]\ntransfer_time_to_gib_per_min = inf\n",
        &["policy.toml placement.transfer_time_to_gib_per_min non_finite"],
    ),
    (
        "GA-1",
        "[placement]\ntransfer_time_to_gib_per_min = nan\n",
        &["policy.toml placement.transfer_time_to_gib_per_min non_finite"],
    ),
    (
        "GA-1",
        "[alerts]\ncost_usd_thresholds = [1.0, inf]\n",
        &["policy.toml alerts.cost_usd_thresholds[1] non_finite"],
    ),
    (
        "GA-1",
        "[alerts]\ncost_usd_thresholds = [nan, 2]\n",
        &["policy.toml alerts.cost_usd_thresholds[0] non_finite"],
    ),
    (
        "GA-1",
        "[quota]\nhuman_reserve_pct = -inf\n",
        &["policy.toml quota.human_reserve_pct non_finite"],
    ),
    (
        "GA-1",
        "[ui]\nintent_enabled = { a = nan }\n",
        &[
            "policy.toml ui.intent_enabled wrong_type",
            "policy.toml ui.intent_enabled.a non_finite",
        ],
    ),
    (
        "GA-1",
        "[alerts]\ncost_usd_thresholds = [1, { a = -inf }]\n",
        &[
            "policy.toml alerts.cost_usd_thresholds not_positive_numbers",
            "policy.toml alerts.cost_usd_thresholds[1].a non_finite",
        ],
    ),
    (
        "GA-1",
        "[ui]\nzoom = inf\n",
        &[
            "policy.toml ui.zoom non_finite",
            "policy.toml ui.zoom unknown_key",
        ],
    ),
    ("GA-2", PAST_MAX, &["policy.toml File toml_syntax"]),
    ("GA-2", PAST_MIN, &["policy.toml File toml_syntax"]),
];

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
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
    let texts: Vec<&str> = DEPARTURES.iter().map(|d| d.1).collect();
    let secrets: Vec<(&str, String)> = secret_departures()
        .into_iter()
        .map(|(_, text, _)| (sc::POLICY, text))
        .collect();
    let sent = json!({
        "departures": texts,
        "bounds": [I64_MAX, I64_MIN],
        "secret_departures": secrets,
    });
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(sent.to_string().as_bytes())
        .expect("the driver reads the departures");
    let out = child.wait_with_output().expect("the driver runs");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
});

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
        Type::Str => "str",
        Type::List => "list",
        Type::Table => "dict",
    };
    s(&REFERENCE["type_names"][key]).to_string()
}

/// The reference's sentence for a problem.
fn ko(p: &Problem) -> String {
    let at = match &p.at {
        At::File => String::new(),
        At::Table(path) => format!(" [{path}]"),
        At::Key(path) => format!(" {path}"),
        At::Line(n) => format!(" {n}번째 줄"),
    };
    let what = match &p.kind {
        ProblemKind::Syntax { .. } => "TOML 문법 오류: ".to_string(),
        ProblemKind::ConcurrencyKey => {
            "동시 실행 개수를 고정하는 키는 쓸 수 없습니다. 개수는 측정으로 정합니다".to_string()
        }
        ProblemKind::Secret { kind } => {
            format!("비밀값처럼 보이는 값({kind})이 있습니다. 비밀값은 키체인에 넣으세요")
        }
        ProblemKind::UnknownKey { allowed } => {
            format!("모르는 키입니다. 쓸 수 있는 키: {}", allowed.join(", "))
        }
        ProblemKind::WrongType { want } => format!("{} 값이어야 합니다", type_name(*want)),
        ProblemKind::NotOneOf { allowed, got } => format!(
            "{} 중 하나여야 합니다 (지금 {})",
            allowed
                .iter()
                .map(|a| format!("\"{a}\""))
                .collect::<Vec<_>>()
                .join(" 또는 "),
            py_str(got)
        ),
        ProblemKind::NotBetween { lo, hi, got } => {
            format!("{lo}~{hi} 사이여야 합니다 (지금 {})", number(*got))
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
        other => panic!("no reference sentence for {other:?}"),
    };
    format!("{}{at}: {what}", p.file)
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn check(text: &str) -> (Option<Policy>, Vec<Problem>) {
    let mut problems = Vec::new();
    let policy = sc::read_toml(sc::POLICY, text, &mut problems)
        .map(|doc| sc::parse_policy(&doc, &mut problems));
    (policy, problems)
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
        let want = sorted(strings(&c["errors"]));
        assert_eq!(sorted(problems.iter().map(ko).collect()), want, "{text}");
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
    for ((id, text, engine), reference) in DEPARTURES.iter().zip(answers) {
        assert!(WHY.iter().any(|(w, _)| w == id), "{id} has a reason");
        assert_eq!(s(&reference["text"]), *text);
        let (_, problems) = check(text);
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
