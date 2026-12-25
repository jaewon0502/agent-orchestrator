//! The R1 worker's structured report (handoff.py, §10). Claims are unverified.

use orch_contract::{
    Counterexample, DisplayText, Ecosystem, PackageChange, PremiseBroken, TextOrigin,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(super) use crate::clean::clean_text;
use crate::pystr::{py_rstrip, py_strip};
use crate::redact::redact;

/// The worker needs a package added, upgraded or removed (§25.5).
pub const MISSING_DEPENDENCY: &str = "missing_dependency";

/// A premise review found that the card rests on something that is not so (§25.5 U54).
pub const PREMISE_BROKEN: &str = "premise_broken";

pub const BLOCKED_REASONS: [&str; 5] = [
    "spec_conflict",
    "needs_contract_change",
    "missing_subtask",
    "missing_env",
    MISSING_DEPENDENCY,
];

const CLAIM_MAX_CHARS: usize = 2000;
const RULED_OUT_MAX_ITEMS: usize = 20;
const RULED_OUT_MAX_CHARS: usize = 500;
const PREMISE_MAX_CHARS: usize = 500;
const FIELDS: [&str; 5] = [
    "status",
    "blocked_reason",
    "claims",
    MISSING_DEPENDENCY,
    PREMISE_BROKEN,
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkerStatus {
    pub status: String,
    pub blocked_reason: Option<String>,
    pub claims: Value,
    /// With [`MISSING_DEPENDENCY`], unless the manager cannot take what it names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_dependency: Option<MissingDependency>,
    /// With the status [`PREMISE_BROKEN`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premise_broken: Option<PremiseBroken>,
}

impl WorkerStatus {
    /// Only a review is asked whether a premise holds. From another worker it says that the
    /// card cannot be done as it is.
    pub(super) fn of_no_review(mut self) -> Self {
        if self.premise_broken.take().is_some() {
            "blocked".clone_into(&mut self.status);
            self.blocked_reason = Some("spec_conflict".to_owned());
        }
        self
    }
}

/// What the review says is not so. None without a premise, what shows it and another way.
fn premise_broken(value: &Value) -> Option<PremiseBroken> {
    let words = |value: &Value, limit| {
        let text = claim(&redact(value.as_str()?), limit);
        (!text.is_empty()).then(|| DisplayText::new(text, TextOrigin::Worker))
    };
    let shown = &value["counterexample"];
    let argv = shown["argv"].as_array().into_iter().flatten();
    let argv: Option<Vec<String>> = argv.map(|a| a.as_str().map(str::to_owned)).collect();
    Some(PremiseBroken {
        premise: words(&value["premise"], PREMISE_MAX_CHARS)?,
        evidence: words(&value["evidence"], CLAIM_MAX_CHARS)?,
        proposal: words(&value["proposal"], CLAIM_MAX_CHARS)?,
        counterexample: argv.filter(|argv| !argv.is_empty()).and_then(|argv| {
            Some(Counterexample {
                argv,
                observed: words(&shown["observed"], CLAIM_MAX_CHARS)?,
                required: words(&shown["required"], CLAIM_MAX_CHARS)?,
                reproduced: None,
            })
        }),
        weakens_acceptance: value["weakens_acceptance"].as_bool()?,
    })
}

/// The package change a worker asks for (DESIGN.md §25.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissingDependency {
    pub ecosystem: Ecosystem,
    pub name: String,
    #[serde(default)]
    pub version_spec: Option<String>,
    pub change: PackageChange,
    pub reason: String,
}

impl MissingDependency {
    /// The request, when the manager can take it.
    fn read(value: &Value) -> Option<Self> {
        let mut asked: Self = serde_json::from_value(value.clone()).ok()?;
        asked.version_spec = versions(asked.version_spec);
        asked.reason = claim(&redact(&asked.reason), RULED_OUT_MAX_CHARS);
        asked.valid().then_some(asked)
    }

    /// Whether the name and versions are ones of the registry: no address, no path and no
    /// option of the package manager (§27.9).
    #[must_use]
    pub fn valid(&self) -> bool {
        valid_name(self.ecosystem, &self.name)
            && valid_versions(self.ecosystem, self.version_spec.as_deref().unwrap_or("1"))
    }

    /// Name and versions as the package manager and the person read them, such as `pandas>=2`
    /// and `react@^18`.
    #[must_use]
    pub fn spec(&self) -> String {
        let name = &self.name;
        match self.version_spec.as_deref() {
            None => name.clone(),
            Some(v) if self.ecosystem != Ecosystem::Pypi => format!("{name}@{v}"),
            Some(v) if v.starts_with(|c: char| c.is_ascii_digit()) => format!("{name}=={v}"),
            Some(v) => format!("{name}{v}"),
        }
    }
}

fn valid_name(ecosystem: Ecosystem, name: &str) -> bool {
    let part = |text: &str, more: &str| {
        text.starts_with(|c: char| c.is_ascii_alphanumeric())
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
    };
    let known = match ecosystem {
        Ecosystem::Pypi => {
            let (base, extras) = name.split_once('[').unwrap_or((name, "]"));
            part(base, "-_.")
                && extras
                    .strip_suffix(']')
                    .is_some_and(|e| extras == "]" || e.split(',').all(|e| part(e.trim(), "-_.")))
        }
        Ecosystem::Npm => match name.strip_prefix('@') {
            Some(scoped) => scoped
                .split_once('/')
                .is_some_and(|(scope, name)| part(scope, "-_.") && part(name, "-_.")),
            None => part(name, "-_."),
        },
        Ecosystem::Crates => part(name, "-_"),
        // A module's path begins with the host it comes from.
        Ecosystem::Go => {
            name.split('/').all(|p| part(p, "-_.~"))
                && name.split('/').next().is_some_and(|h| h.contains('.'))
        }
        // apt reads `name-` as the removal of `name`.
        Ecosystem::System => part(name, "-_.+@") && !name.ends_with('-'),
        _ => false,
    };
    known && name.len() <= 200
}

/// `text` unless it asks for no version of its own, in the words models use for that.
pub(crate) fn versions(text: Option<String>) -> Option<String> {
    text.filter(|v| !["", "*", "any", "latest"].contains(&&*v.trim().to_ascii_lowercase()))
}

fn valid_versions(ecosystem: Ecosystem, spec: &str) -> bool {
    spec.len() <= 100
        && !spec.starts_with('-')
        && spec
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " .,*+-_^~<>=!|".contains(c))
        && (ecosystem != Ecosystem::Pypi || conditions(spec))
}

/// Whether `spec` is one version, or conditions such as `>=2,<3`. pip and uv read the text right
/// after the name, so anything else would be the name of another package.
fn conditions(spec: &str) -> bool {
    const SIGNS: [&str; 8] = ["===", "==", ">=", "<=", "~=", "!=", "<", ">"];
    let number = |text: &str| text.trim_start().starts_with(|c: char| c.is_ascii_digit());
    number(spec)
        || spec.split(',').all(|part| {
            let part = part.trim_start();
            let version = SIGNS.iter().find_map(|sign| part.strip_prefix(sign));
            version.is_some_and(number)
        })
}

/// Accept either a structured object or one JSON encoding of that object.
/// Validate the entire report before applying the limits on retained claims.
#[must_use]
pub fn parse_worker_status(obj: &Value) -> Option<WorkerStatus> {
    let decoded;
    let obj = if let Some(text) = obj.as_str() {
        decoded = serde_json::from_str::<Value>(text).ok()?;
        &decoded
    } else {
        obj
    };
    let report = obj.as_object()?;
    if report.keys().any(|k| !FIELDS.contains(&k.as_str())) {
        return None;
    }
    let reason = match report.get("blocked_reason") {
        Some(Value::String(s)) if BLOCKED_REASONS.contains(&s.as_str()) => Some(s),
        None => None,
        _ => return None,
    };
    let status = report.get("status")?.as_str()?;
    let mut premise = None;
    let blocked_reason = match status {
        "done" => None,
        PREMISE_BROKEN => {
            premise = Some(premise_broken(report.get(PREMISE_BROKEN)?)?);
            None
        }
        "blocked" => Some(reason?.clone()),
        _ => return None,
    };
    let claims = report.get("claims")?.as_object()?;
    let done = claims.get("done")?.as_str()?;
    let remaining = claims.get("remaining")?.as_str()?;
    let caution = claims.get("caution")?.as_str()?;
    let ruled = claims.get("ruled_out")?.as_array()?;
    if claims.len() != 4 || !ruled.iter().all(Value::is_string) {
        return None;
    }
    let ruled_out: Vec<_> = ruled
        .iter()
        .take(RULED_OUT_MAX_ITEMS)
        .filter_map(Value::as_str)
        .map(|s| claim(s, RULED_OUT_MAX_CHARS))
        .collect();
    Some(WorkerStatus {
        status: status.to_owned(),
        missing_dependency: report
            .get(MISSING_DEPENDENCY)
            .filter(|_| blocked_reason.as_deref() == Some(MISSING_DEPENDENCY))
            .and_then(MissingDependency::read),
        premise_broken: premise,
        blocked_reason,
        claims: json!({
            "done": claim(done, CLAIM_MAX_CHARS),
            "remaining": claim(remaining, CLAIM_MAX_CHARS),
            "caution": claim(caution, CLAIM_MAX_CHARS),
            "ruled_out": ruled_out,
        }),
    })
}

fn claim(text: &str, limit: usize) -> String {
    let cleaned = clean_text(text);
    let trimmed = py_strip(&cleaned);
    if let Some((at, _)) = trimmed.char_indices().nth(limit) {
        format!("{} …", py_rstrip(&trimmed[..at]))
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(ecosystem: &str, name: &str, spec: &str) -> Option<MissingDependency> {
        let report = json!({
            "status": "blocked", "blocked_reason": MISSING_DEPENDENCY,
            "missing_dependency": {
                "ecosystem": ecosystem, "name": name, "version_spec": spec, "change": "add",
                "reason": "needed",
            },
            "claims": {"done": "", "remaining": "", "caution": "", "ruled_out": []},
        });
        let status = parse_worker_status(&report).expect("a report");
        assert_eq!(status.blocked_reason.as_deref(), Some(MISSING_DEPENDENCY));
        status.missing_dependency
    }

    #[test]
    fn a_package_is_named_as_its_registry_names_it() {
        for (ecosystem, name, spec, shown) in [
            ("pypi", "pandas", ">=2,<3", "pandas>=2,<3"),
            ("pypi", "uvicorn[standard]", "", "uvicorn[standard]"),
            ("pypi", "ruff", "0.9.1", "ruff==0.9.1"),
            ("npm", "@types/node", "^24", "@types/node@^24"),
            ("npm", "react", " ", "react"),
            // Words for no version of their own, which pip would read as a part of the name.
            ("pypi", "pandas", "latest", "pandas"),
            ("pypi", "pandas", " Any ", "pandas"),
            ("npm", "react", "*", "react"),
            ("crates", "serde_json", "1", "serde_json@1"),
            (
                "go",
                "golang.org/x/text",
                "v0.20.0",
                "golang.org/x/text@v0.20.0",
            ),
            ("system", "ffmpeg", "", "ffmpeg"),
            ("system", "g++", "", "g++"),
            ("system", "python@3.12", "", "python@3.12"),
        ] {
            assert_eq!(asked(ecosystem, name, spec).expect(name).spec(), shown);
        }
        // An address, a path, an option, or another registry: the person has to look at it.
        for (ecosystem, name, spec) in [
            ("pypi", "git+https://example.com/a", ""),
            ("pypi", "a @ https://example.com/a.whl", ""),
            ("pypi", "../a", ""),
            ("pypi", "--index-url", ""),
            ("pypi", "a", "@ file:///tmp/a"),
            ("pypi", "pandas", "stable"),
            ("pypi", "pandas", "^2"),
            ("pypi", "pandas", ">=2,extra"),
            ("pypi", "pandas", "-dev"),
            ("npm", "a/b", ""),
            ("npm", "a", "npm:b@1"),
            ("npm", "a", "github:b/c"),
            ("npm", "a", "-g"),
            ("crates", "a/b", "1"),
            ("go", "text", ""),
            ("go", "example.com/../a", ""),
            ("system", "openssl-", ""),
            ("system", "--cask", ""),
            ("system", "user/tap/a", ""),
            ("system", "./a.rb", ""),
            ("system", "https://example.com/a.rb", ""),
            ("system", "a b", ""),
            ("system", "a;b", ""),
            ("conda", "a", ""),
        ] {
            assert_eq!(asked(ecosystem, name, spec), None, "{name} {spec}");
        }
    }
    #[test]
    fn a_broken_premise_is_a_workers_text_and_needs_what_shows_it() {
        let report = |broken: Value| {
            parse_worker_status(&json!({
                "status": PREMISE_BROKEN, PREMISE_BROKEN: broken,
                "claims": {"done": "", "remaining": "", "caution": "", "ruled_out": []},
            }))
        };
        let mut broken = json!({
            "premise": "It is \u{1b}[31ma cookie sk-ant-api03-AAAAAAAAAAAAAAAAAAAA",
            "evidence": "pytest says 401", "proposal": "x".repeat(3000),
            "weakens_acceptance": true,
        });
        let said = report(broken.clone()).unwrap();
        assert_eq!(said.status, PREMISE_BROKEN);
        let said = said.premise_broken.unwrap();
        assert_eq!(said.premise.origin(), TextOrigin::Worker);
        let premise = said.premise.text();
        assert!(
            premise.contains("a cookie")
                && !premise.contains("sk-ant")
                && !premise.contains('\u{1b}')
        );
        assert!(said.proposal.text().chars().count() < 2100);
        assert!(said.weakens_acceptance && said.counterexample.is_none());

        broken["counterexample"] =
            json!({"argv": ["pytest", "tests"], "observed": "401", "required": "200"});
        let shown = report(broken.clone()).unwrap().premise_broken.unwrap();
        let ordinary = report(broken.clone()).unwrap().of_no_review();
        assert_eq!(ordinary.status, "blocked");
        assert_eq!(ordinary.blocked_reason.as_deref(), Some("spec_conflict"));
        assert!(ordinary.premise_broken.is_none());
        let shown = shown.counterexample.unwrap();
        assert_eq!((shown.argv.len(), shown.reproduced), (2, None));

        for missing in ["premise", "evidence", "proposal"] {
            let mut less = broken.clone();
            less[missing] = json!(" ");
            assert!(report(less).is_none(), "{missing}");
        }
        assert!(report(Value::Null).is_none());
    }
}
