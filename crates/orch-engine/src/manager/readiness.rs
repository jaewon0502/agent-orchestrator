//! R2 gate for the single-worker command (r2places.py, DN-19 and DN-13).
//! Only use observations for the applied hosts and current main. The resident
//! checker owns preflight and baseline scheduling. Missing evidence means wait.

use orch_contract::BasePolarity;
use orch_store::{Connection, canon::dumps, read};
use serde_json::{Value, json};

use super::{applied::Snapshot, codec, ports::Check};
use crate::model::{CardKind, CardState, DoneCriterion};
use crate::stacks::{Stack, Tools};
use crate::{gitops::Canonical, mergeq::MAIN_REF};

fn digest(s: &str) -> String {
    crate::hex::sha256(s)
}

pub(super) struct Place {
    id: String,
    image: String,
    image_id: String,
    local_policy: Option<String>,
    /// Where the runners other than pytest come from, for local checks.
    tools: Option<Tools>,
    pub shadows: Vec<String>,
}

pub(super) fn place(conn: &Connection, config: &Snapshot, now: f64) -> Option<Place> {
    let doc: toml::Table = toml::from_str(config.files.get("hosts.toml")?).ok()?;
    let hosts = doc.get("hosts")?.as_table()?;
    let mut query = conn
        .prepare(
            "SELECT h.id, h.kind, h.config, p.image_id, i.shadow_names
         FROM hosts h JOIN r2_places p ON p.host_id = h.id
         JOIN r2_images i ON i.image_id = p.image_id
         WHERE h.enabled = 1 AND h.in_config = 1 AND h.kind IN ('docker_local','docker_remote')
           AND p.preflight_ok = 1 AND p.down = 0 AND p.image_id != ''
           AND p.preflight_at BETWEEN ?1 AND ?2 AND i.shadow_probed_at <= ?2
         ORDER BY h.kind = 'docker_remote' DESC, h.rowid",
        )
        .ok()?;
    let mut rows = query.query((config.applied_at, now)).ok()?;
    while let Some(row) = rows.next().ok()? {
        let id: String = row.get(0).ok()?;
        let kind: String = row.get(1).ok()?;
        let host = hosts.get(&id)?.as_table()?;
        if !host.get("enabled")?.as_bool()?
            || host
                .get("kind")
                .map_or(Some(id.as_str()), toml::Value::as_str)?
                != kind
        {
            continue;
        }
        let image = host.get("r2_image")?.as_str()?;
        let saved: Value = serde_json::from_str(&row.get::<_, String>(2).ok()?).ok()?;
        if image.is_empty() || saved["r2_image"] != image {
            return None;
        }
        return Some(Place {
            id,
            image: image.into(),
            image_id: row.get(3).ok()?,
            local_policy: None,
            tools: None,
            shadows: serde_json::from_str(&row.get::<_, String>(4).ok()?).ok()?,
        });
    }
    None
}

/// The version of the rules a change is checked by. One more whenever they turn down what they
/// let pass before: a pass from before then counts for nothing (DN-13).
const CHECK_RULES_VERSION: u32 = 2;
/// The same for how the whole suite is read on main, where no change is looked at.
const BASELINE_RULES_VERSION: u32 = 1;

impl Place {
    pub(super) fn local(runner: &super::local::Local, policy: &Snapshot) -> Self {
        Self {
            id: "local".into(),
            image: String::new(),
            image_id: runner.identity().into(),
            local_policy: Some(policy.hash.clone()),
            tools: Some(runner.tools().clone()),
            shadows: runner.shadows().to_vec(),
        }
    }

    pub(super) fn is_local(&self) -> bool {
        self.local_policy.is_some()
    }

    fn parts(&self) -> Value {
        let mut shadows: Vec<_> = self.shadows.iter().map(String::as_str).collect();
        shadows.sort_unstable();
        if let Some(policy) = &self.local_policy {
            return json!({
                "runner": "local-pytest-v1", "environment": self.image_id,
                "policy": policy,
                "shadows": digest(&shadows.join("\n")),
            });
        }
        json!({
            "host": self.id, "image": self.image, "image_id": self.image_id,
            "memory_mb": 2048, "cpus": 2.0, "pids": 512, "timeout_s": 1800.0,
            "workdir": "/work", "junit_dir": "/out", "shadows": digest(&shadows.join("\n"))
        })
    }

    /// The programs that run `criteria` here, apart from pytest: that one is in `parts`.
    fn programs<'a>(&self, criteria: impl Iterator<Item = &'a DoneCriterion>) -> Option<Value> {
        let tools = self.tools.as_ref()?;
        let found: serde_json::Map<_, _> = criteria
            .filter_map(|c| Stack::of(&c.runner).filter(|s| *s != Stack::Pytest))
            .map(|s| (s.runner().to_owned(), json!(tools.identity(s))))
            .collect();
        (!found.is_empty()).then_some(Value::Object(found))
    }

    // r2places.check_key: red checks of a test card and candidate rechecks
    // are distinct. Other cards may share a result across phases.
    pub(super) fn check_key(
        &self,
        job: &Check<'_>,
        full: Option<&DoneCriterion>,
        builds: &[&crate::model::Card],
    ) -> String {
        let phase = match (job.card.spec.kind, job.recheck) {
            (CardKind::Test, true) => "merge",
            (CardKind::Test, false) => "attempt",
            _ => "",
        };
        let mut inputs = json!({
            "spec": codec::spec_sha256(&job.card.spec),
            "phase": phase,
            "base_tree": job
                .red_base_tree
                .filter(|_| job.card.spec.end_to_end)
                .unwrap_or(job.base_tree),
            "pin": job.pin.map(|p| json!({
                "commit": p.commit, "tree": p.tree, "paths": p.paths, "hashes": p.file_hashes,
            })),
            "full_test": full.map(codec::criterion_value),
            "acc_paths": job.acceptance_paths,
            "goal_ids": job.test_ids,
            "place": self.parts(),
            "rules": CHECK_RULES_VERSION,
        });
        if let Some(proofs) = job.proofs {
            inputs["proofs"] = proofs.inputs();
        }
        if let Some(guards) = job.guards {
            inputs["guards"] = guards.inputs();
        }
        let forbidden = job.decisions.iter().filter(|d| !d.forbid_paths.is_empty());
        let forbidden: Vec<_> = forbidden.map(|d| (&d.number, &d.forbid_paths)).collect();
        if !forbidden.is_empty() {
            inputs["decisions"] = json!(forbidden);
        }
        // A chore's result is also read before its merge, which knows no undone tree.
        let test = job.card.spec.kind == CardKind::Test;
        if let Some(undone) = job
            .red_base_tree
            .filter(|_| test && !job.card.spec.end_to_end)
        {
            inputs["without_builds"] = json!(undone);
        }
        if job.on_base == BasePolarity::MustPass {
            inputs["on_base"] = json!(job.on_base);
        }
        if self.is_local() && test {
            let mut previews: Vec<_> = builds
                .iter()
                .map(|b| {
                    (
                        &b.id,
                        b.state == CardState::Cancelled,
                        codec::spec_sha256(&b.spec),
                    )
                })
                .collect();
            previews.sort_unstable();
            inputs["build_previews"] = json!(previews);
        }
        if let Some(programs) = self.programs(
            job.card
                .spec
                .done_criteria
                .iter()
                .chain(full)
                .chain(builds.iter().flat_map(|b| &b.spec.done_criteria)),
        ) {
            inputs["programs"] = programs;
        }
        format!("ck1:{}", digest(&dumps(&inputs)))
    }
}

fn baseline_key(place: Place, criterion: &Value) -> Option<String> {
    let c = codec::criterion(criterion).ok()?;
    Some(full_test_key(&place, &c))
}

/// r2places `_baseline_key`: the stored baseline's config key.
pub(super) fn full_test_key(place: &Place, c: &DoneCriterion) -> String {
    let mut inputs = json!({
        "full_test": codec::criterion_value(c),
        "place": place.parts(),
        "rules": BASELINE_RULES_VERSION,
    });
    if let Some(programs) = place.programs(std::iter::once(c)) {
        inputs["programs"] = programs;
    }
    format!("ck1:{}", digest(&dumps(&inputs)))
}

fn usable(raw: &str) -> Option<bool> {
    let rec: Value = serde_json::from_str(raw).ok()?;
    let report = &rec["report"];
    report["format"].as_str()?;
    if let Some(errors) = report.get("collection_errors")
        && !errors.as_array()?.is_empty()
    {
        return Some(false);
    }
    Some(report["cases"].as_array()?.iter().all(|case| {
        case.as_array().is_some_and(|a| a.len() >= 5)
            && matches!(
                case[1].as_str(),
                Some("passed" | "failed" | "error" | "skipped")
            )
    }))
}

pub(super) fn ready(
    conn: &Connection,
    config: &Snapshot,
    git: &Canonical,
    repo: &str,
    now: f64,
) -> bool {
    let Some(place) = place(conn, config, now) else {
        return false;
    };
    let Ok(criterion) = read::kv_get(conn, &format!("repo:{repo}:full_test")) else {
        return false;
    };
    let Some(ft) = criterion.filter(|v| !v.is_null()) else {
        return true;
    };
    let Some(key) = baseline_key(place, &ft) else {
        return false;
    };
    let Ok(tree) = git.tree_of(MAIN_REF) else {
        return false;
    };
    // A red main is usable. Only a matching, collectable baseline qualifies.
    conn.query_row(
        "SELECT report FROM check_results WHERE purpose = 'baseline' AND from_tree = ''
         AND repo_id = ? AND tree = ? AND config_key = ? AND outcome IN ('pass', 'fail')
         AND checked_at BETWEEN ? AND ?",
        (repo, tree, key, now - 14. * 86400., now),
        |r| r.get::<_, String>(0),
    )
    .is_ok_and(|r| usable(&r) == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decisions::{Decision, record};
    use crate::gitops::{Git, GitOptions};
    use crate::model::{Card, CardSpec};

    /// The rules can differ on one base tree: a record runs out, and an older version of the
    /// engine asked for none.
    #[test]
    fn a_result_is_kept_apart_from_one_under_other_forbidden_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let git = Git::new(&tmp.path().join("gitconfig"), GitOptions::default()).unwrap();
        let git = Canonical::new(git, &tmp.path().join("r.git"));
        let spec = CardSpec::new("a", CardKind::Chore, "A", "Edit a.txt");
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Checking);
        let place = Place {
            id: "mac".into(),
            image: String::new(),
            image_id: String::new(),
            local_policy: None,
            tools: None,
            shadows: Vec::new(),
        };
        let key = |decisions: &[Decision]| {
            let job = Check {
                git: &git,
                card: &card,
                attempt_id: "A1",
                base_tree: "base",
                pin: None,
                red_base_tree: None,
                on_base: BasePolarity::MustFail,
                from_tree: "base",
                tree: "tree",
                recheck: false,
                acceptance_paths: &[],
                decisions,
                test_ids: &[],
                required_test_ids: &[],
                proofs: None,
                guards: None,
            };
            place.check_key(&job, None, &[])
        };
        let words = record("0001-a.md", "scope = [\"**\"]").unwrap();
        let rule = record("0002-a.md", "scope = [\"**\"]\nforbid_paths = [\"b\"]").unwrap();
        assert_eq!(key(&[]), key(std::slice::from_ref(&words)));
        assert_ne!(key(&[]), key(&[words, rule]));
    }
}
