//! Interpretation of agy 1.5.25's usage envelope (§4.4, DN-12). Raw
//! responses can contain account information and must never be logged.

use serde_json::Value;

fn groups(text: &str) -> Option<Vec<Value>> {
    fn envelope(v: &Value) -> bool {
        v["command"]["name"] == "usage" && v["command"]["data"]["groups"].is_array()
    }
    let mut response = serde_json::from_str::<Value>(text).ok().or_else(|| {
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .find(envelope)
    })?;
    if !envelope(&response) || (!response["status"].is_null() && response["status"] != "SUCCESS") {
        return None;
    }
    let Value::Array(groups) = response["command"]["data"]["groups"].take() else {
        return None;
    };
    Some(groups)
}

/// Require a successful exit separately. At least one quota bucket proves
/// login even when the account has no remaining allowance.
#[must_use]
pub fn usage_ready(text: &str) -> bool {
    groups(text).is_some_and(|groups| {
        groups
            .iter()
            .any(|g| g["buckets"].as_array().is_some_and(|b| !b.is_empty()))
    })
}

fn slug(name: &str) -> String {
    name.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn model_keys(model: &str, models: Option<&str>) -> Vec<String> {
    let id = slug(model);
    let mut keys = vec![id.clone()];
    if let Some((stem, effort)) = id.rsplit_once('-')
        && super::EFFORTS.contains(&effort)
    {
        keys.push(stem.to_string());
    }
    // Some orchestrator ids do not resemble the labels in the group.
    // The model catalog is tab-separated, without a JSON envelope.
    for line in models.unwrap_or_default().lines() {
        let Some((name, label)) = line.split_once('\t') else {
            continue;
        };
        if name.trim() != model.trim() || label.trim().is_empty() {
            continue;
        }
        keys.push(slug(label));
        if let Some((short, effort)) = label
            .trim()
            .strip_suffix(')')
            .and_then(|s| s.rsplit_once('('))
            && super::EFFORTS.contains(&effort.to_ascii_lowercase().as_str())
        {
            keys.push(slug(short));
        }
        break;
    }
    keys.retain(|s| !s.is_empty());
    keys
}

fn matches_model(group: &Value, keys: &[String]) -> bool {
    let Some(description) = group["description"].as_str() else {
        return false;
    };
    description
        .to_ascii_lowercase()
        .split_once("models within this group")
        .and_then(|(_, tail)| tail.trim_start().strip_prefix(':'))
        .is_some_and(|labels| labels.split(',').any(|label| keys.contains(&slug(label))))
}

/// Match exactly one quota group by model id or optional catalog label.
/// A zero window proves exhaustion. Never infer headroom from unreadable data.
#[must_use]
pub fn quota_headroom(text: &str, model: &str, models: Option<&str>) -> Option<bool> {
    let groups = groups(text)?;
    let keys = model_keys(model, models);
    let mut hits = groups.iter().filter(|g| matches_model(g, &keys));
    let buckets = hits.next()?["buckets"].as_array()?;
    if hits.next().is_some() || buckets.is_empty() {
        return None;
    }
    let mut known = true;
    for bucket in buckets {
        match bucket["remaining_fraction"].as_f64() {
            Some(0.0) => return Some(false),
            Some(value) if (0.0..=1.0).contains(&value) => {}
            _ => known = false,
        }
    }
    known.then_some(true)
}
