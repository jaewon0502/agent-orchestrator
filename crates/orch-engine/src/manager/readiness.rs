//! R2 gate for the single-worker command (r2places.py, DN-19 and DN-13).
//! Only use observations for the applied hosts and current main. The resident
//! checker owns preflight and baseline scheduling. Missing evidence means wait.

use orch_store::{Connection, canon::dumps, read};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{applied::Config, codec};
use crate::{gitops::Canonical, mergeq::MAIN_REF};

fn digest(s: &str) -> String {
    Sha256::digest(s)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Place {
    id: String,
    image: String,
    image_id: String,
    shadows: Vec<String>,
}

fn place(conn: &Connection, config: &Config, now: f64) -> Option<Place> {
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
            shadows: serde_json::from_str(&row.get::<_, String>(4).ok()?).ok()?,
        });
    }
    None
}

fn baseline_key(mut place: Place, criterion: &Value) -> Option<String> {
    let c = codec::criterion(criterion).ok()?;
    place.shadows.sort();
    let inputs = json!({
        "full_test": {
            "runner": c.runner, "argv": c.argv,
            "expect": {"tests_min": c.expect.tests_min, "failed": c.expect.failed, "skipped": c.expect.skipped}
        },
        "place": {
            "host": place.id, "image": place.image, "image_id": place.image_id,
            "memory_mb": 2048, "cpus": 2.0, "pids": 512, "timeout_s": 1800.0,
            "workdir": "/work", "junit_dir": "/out", "shadows": digest(&place.shadows.join("\n"))
        },
        "rules": 1,
    });
    Some(format!("ck1:{}", digest(&dumps(&inputs))))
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
    config: &Config,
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
