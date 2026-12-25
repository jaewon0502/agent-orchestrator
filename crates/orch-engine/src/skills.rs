//! Personal skill scanning, confirmation, exclusion, and prompt rendering (DESIGN.md §24.4,
//! §27.5, §27.14, U42).
//!
//! Skills are discovered only from explicit user skill directories (never from target
//! repositories), read as regular non-symlink files within a strict size cap, hashed with
//! SHA-256, screened for secrets and host-only dependencies, and stored in schema 4
//! `personal_skills`. Workers only ever receive confirmed skills whose current on-disk
//! SHA-256 still matches `confirmed_sha256`, stripped to name + description + neutralized
//! markdown body within a 16 KiB total budget.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use orch_contract::ids::{Kind, parse_id};
use orch_contract::{MessageKey, MessageRef, PersonalSkill, SkillSource, SkillState};
use orch_store::{Connection, StoreError, v4};

use crate::manager::apply::applied_policy;
use crate::{hex, redact};

mod matcher;

pub(crate) use matcher::{of_card, of_design, of_plan};

/// Maximum bytes read from a single `SKILL.md` file.
pub const MAX_SKILL_FILE_BYTES: u64 = 64 * 1024;
/// Maximum number of personal skills attached to one worker prompt (§24.4).
pub const MAX_PROMPT_SKILLS: usize = 3;
/// Total UTF-8 byte cap for the rendered personal-skills prompt block (§24.4).
pub const MAX_PROMPT_SKILLS_BYTES: usize = 16 * 1024;

const PROMPT_PRIORITY_HEADER: &str = "Personal skills (advisory): orch rules take precedence; skip any step requiring network, MCP, credentials, commit, push, or deploy.";

/// A candidate personal skill scanned from disk.
#[derive(Clone, Debug, PartialEq)]
pub struct ScannedSkill {
    pub name: String,
    pub source: SkillSource,
    pub path: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub host_only_hint: Option<MessageRef>,
}

/// Parsed fields retained from a `SKILL.md` file (§24.4: name, description, body only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSkillDoc {
    pub name: Option<String>,
    pub description: Option<String>,
    pub body: String,
}

/// Outcome of confirming a batch of reviewed skills (`ActionParams::SkillsConfirm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmOutcome {
    /// All requested skills matched their reviewed SHA-256 and were confirmed.
    Confirmed(usize),
    /// At least one skill's on-disk/DB SHA-256 changed after the user reviewed it.
    Stale,
    /// Invalid request (empty, mismatched lengths, duplicate ID, unknown ID, or non-selectable).
    Invalid,
}

/// Default personal skill directories under `home` (§24.4).
#[must_use]
pub fn default_skill_roots(home: &Path) -> Vec<(SkillSource, PathBuf)> {
    vec![
        (SkillSource::Claude, home.join(".claude").join("skills")),
        (SkillSource::Agents, home.join(".agents").join("skills")),
        (SkillSource::Codex, home.join(".codex").join("skills")),
        (
            SkillSource::Other,
            home.join(".gemini").join("antigravity").join("skills"),
        ),
    ]
}

/// Parse a stored `source_kind` string into [`SkillSource`].
#[must_use]
pub fn parse_skill_source(raw: &str) -> Option<SkillSource> {
    match raw {
        "claude" => Some(SkillSource::Claude),
        "agents" => Some(SkillSource::Agents),
        "codex" => Some(SkillSource::Codex),
        "other" => Some(SkillSource::Other),
        _ => None,
    }
}

/// Parse a stored `state` string into [`SkillState`].
#[must_use]
pub fn parse_skill_state(raw: &str) -> Option<SkillState> {
    match raw {
        "confirmed" => Some(SkillState::Confirmed),
        "pending" => Some(SkillState::Pending),
        "changed" => Some(SkillState::Changed),
        "disabled" => Some(SkillState::Disabled),
        _ => None,
    }
}

/// Parse `SKILL.md` frontmatter and body, keeping only `name`, `description`, and body
/// (§24.4) while neutralizing inline `` !`cmd` `` lines into inert quoted text.
#[must_use]
pub fn parse_skill_markdown(raw: &str) -> ParsedSkillDoc {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let (frontmatter, body_raw) = split_frontmatter(&normalized);
    let mut name = None;
    let mut description = None;
    if let Some(fm) = frontmatter {
        for line in fm.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("name:") {
                let cleaned = unquote_yaml_scalar(val);
                if !cleaned.is_empty() {
                    name = Some(cleaned);
                }
            } else if let Some(val) = trimmed.strip_prefix("description:") {
                let cleaned = unquote_yaml_scalar(val);
                if !cleaned.is_empty() {
                    description = Some(cleaned);
                }
            }
        }
    }
    let body = neutralize_command_syntax(body_raw);
    ParsedSkillDoc {
        name,
        description,
        body,
    }
}

/// Detect obvious host-only requirements (credentials, MCP, network/deploy) as a quality
/// filter (§24.4, `skills_host_only.json`).
#[must_use]
pub fn detect_host_only_hint(raw: &str) -> Option<MessageRef> {
    let lower = raw.to_ascii_lowercase();
    let key = if [
        "~/.aws",
        "~/.ssh",
        "keychain",
        "api_key",
        "secret_key",
        "access_token",
        "aws_secret",
        "credentials.json",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        MessageKey::SkillHostOnlyCredentials
    } else if [
        "mcp__",
        "mcp_servers",
        "mcp server",
        "modelcontextprotocol",
        "use_mcp",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        MessageKey::SkillHostOnlyMcp
    } else if [
        "curl ",
        "wget ",
        "http://",
        "https://",
        "vercel ",
        "netlify ",
        "git push",
        "docker push",
        "ssh ",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        MessageKey::SkillHostOnlyNetwork
    } else {
        return None;
    };
    Some(MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    })
}

/// Scan the given `(source, root_dir)` directories for `*/SKILL.md` regular files.
///
/// Symlinks, unreadable entries, oversized files (> [`MAX_SKILL_FILE_BYTES`]), non-UTF-8
/// files, and files triggering [`redact::find`] are silently skipped without exposing secret
/// contents (§24.4).
#[must_use]
pub fn scan_roots(roots: &[(SkillSource, PathBuf)]) -> Vec<ScannedSkill> {
    let mut found = Vec::new();
    let mut seen_paths = HashSet::new();
    for (source, root) in roots {
        let Ok(root_meta) = fs::symlink_metadata(root) else {
            continue;
        };
        if !root_meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        children.sort();
        for child in children {
            let Ok(child_meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if !child_meta.is_dir() {
                continue;
            }
            let skill_file = child.join("SKILL.md");
            let Some(bytes) = read_regular_file_bounded(&skill_file, MAX_SKILL_FILE_BYTES) else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            if !redact::find(text).is_empty() {
                continue;
            }
            let path_str = skill_file.to_string_lossy().into_owned();
            if !seen_paths.insert(path_str.clone()) {
                continue;
            }
            let doc = parse_skill_markdown(text);
            let fallback_name = child
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "skill".to_owned());
            let name = doc
                .name
                .map(|n| strip_controls(&n))
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| strip_controls(&fallback_name));
            let sha256 = hex::sha256(&bytes);
            let size_bytes = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
            let host_only_hint = detect_host_only_hint(text);
            found.push(ScannedSkill {
                name,
                source: *source,
                path: path_str,
                sha256,
                size_bytes,
                host_only_hint,
            });
        }
    }
    found
}

/// Synchronize scanned personal skills into schema 4 `personal_skills`.
///
/// Existing rows preserve their `id`, `confirmed_sha256`, and `disabled` state; a previously
/// confirmed skill whose SHA-256 changed moves to `changed`. Stale rows whose path lies under
/// one of `roots` but no longer exists on disk (or was newly disqualified by secret/size
/// checks) are removed.
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, non-finite `now`, or SQLite failure.
pub fn sync_skills(
    conn: &mut Connection,
    roots: &[(SkillSource, PathBuf)],
    now: f64,
) -> Result<Vec<PersonalSkill>, StoreError> {
    if !now.is_finite() {
        return Err(StoreError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid(
            "personal_skills requires schema version 4",
        ));
    }
    let scanned = scan_roots(roots);
    let root_prefixes: Vec<PathBuf> = roots.iter().map(|(_, p)| p.clone()).collect();
    struct ExistingSkillRow {
        id: String,
        name: String,
        source_kind: String,
        sha256: String,
        confirmed_sha256: Option<String>,
        state: String,
        size_bytes: i64,
        host_only_hint_json: Option<String>,
        updated_at: f64,
    }
    orch_store::write(conn, |tx| {
        let mut by_path: HashMap<String, ExistingSkillRow> = HashMap::new();
        let mut max_id: u64 = 0;
        {
            let mut stmt = tx.prepare(
                "SELECT id, path, name, source_kind, sha256, confirmed_sha256, state, \
                 size_bytes, host_only_hint_json, updated_at FROM personal_skills",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    ExistingSkillRow {
                        id: row.get(0)?,
                        name: row.get(2)?,
                        source_kind: row.get(3)?,
                        sha256: row.get(4)?,
                        confirmed_sha256: row.get(5)?,
                        state: row.get(6)?,
                        size_bytes: row.get(7)?,
                        host_only_hint_json: row.get(8)?,
                        updated_at: row.get(9)?,
                    },
                ))
            })?;
            for item in rows {
                let (path, existing) = item?;
                if let Ok((_, num)) = parse_id(&existing.id, Some(Kind::Skill)) {
                    max_id = max_id.max(num);
                }
                by_path.insert(path, existing);
            }
        }
        let mut active_paths = HashSet::new();
        for item in &scanned {
            active_paths.insert(item.path.as_str());
            let hint_value = item
                .host_only_hint
                .as_ref()
                .map(|m| serde_json::to_value(m).map_err(|_| StoreError::Invalid("invalid hint")))
                .transpose()?;
            let hint_json = hint_value
                .as_ref()
                .map(|v| serde_json::to_string(v).map_err(|_| StoreError::Invalid("invalid hint")))
                .transpose()?;
            let (id, confirmed_sha256, state, updated_at) =
                if let Some(prev) = by_path.get(&item.path) {
                    let next_state = if prev.state == SkillState::Disabled.as_str() {
                        SkillState::Disabled
                    } else if prev.confirmed_sha256.as_deref() == Some(item.sha256.as_str()) {
                        SkillState::Confirmed
                    } else if prev.confirmed_sha256.is_some() {
                        SkillState::Changed
                    } else {
                        SkillState::Pending
                    };
                    let unchanged = prev.name == item.name
                        && prev.source_kind == item.source.as_str()
                        && prev.sha256 == item.sha256
                        && prev.state == next_state.as_str()
                        && prev.size_bytes == item.size_bytes
                        && prev.host_only_hint_json == hint_json
                        && prev.updated_at.is_finite();
                    (
                        prev.id.clone(),
                        prev.confirmed_sha256.clone(),
                        next_state.as_str().to_owned(),
                        if unchanged { prev.updated_at } else { now },
                    )
                } else {
                    max_id += 1;
                    (
                        format!("K{max_id}"),
                        None,
                        SkillState::Pending.as_str().to_owned(),
                        now,
                    )
                };
            v4::upsert_personal_skill(
                tx,
                &v4::PersonalSkillRow {
                    id,
                    name: item.name.clone(),
                    source_kind: item.source.as_str().to_owned(),
                    path: item.path.clone(),
                    sha256: item.sha256.clone(),
                    confirmed_sha256,
                    state,
                    size_bytes: item.size_bytes,
                    host_only_hint: hint_value,
                    updated_at,
                },
            )?;
        }
        for (path, existing) in &by_path {
            if !active_paths.contains(path.as_str())
                && root_prefixes.iter().any(|r| Path::new(path).starts_with(r))
            {
                tx.execute("DELETE FROM personal_skills WHERE id = ?1", [&existing.id])?;
            }
        }
        Ok(())
    })?;
    list_catalog(conn)
}

/// Summary of pending/changed personal skills awaiting human confirmation (`skills_confirm:scan`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PendingSkillsSummary {
    pub new_count: i64,
    pub changed_count: i64,
    pub created_at: f64,
}

/// Summarize valid `pending` and `changed` personal skills for the `skills_confirm:scan` FYI
/// to-do row, using the same row validation as [`list_catalog`]. Returns `Ok(None)` on schema
/// 1–3 databases or when no valid skill needs confirmation.
///
/// # Errors
/// Propagates SQLite database errors.
pub fn pending_summary(conn: &Connection) -> Result<Option<PendingSkillsSummary>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let mut stmt = conn.prepare(
        "SELECT id, source_kind, sha256, state, size_bytes, host_only_hint_json, updated_at \
         FROM personal_skills ORDER BY id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, f64>(6)?,
        ))
    })?;
    let mut seen_ids = HashSet::new();
    let mut new_count: i64 = 0;
    let mut changed_count: i64 = 0;
    let mut earliest: Option<f64> = None;
    for item in rows {
        let (id, source_raw, sha256, state_raw, size_bytes, hint_raw, updated_at) = item?;
        let Ok((_, num)) = parse_id(&id, Some(Kind::Skill)) else {
            continue;
        };
        if !seen_ids.insert(num)
            || size_bytes < 0
            || sha256.len() != 64
            || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || parse_skill_source(&source_raw).is_none()
        {
            continue;
        }
        let Some(state) = parse_skill_state(&state_raw) else {
            continue;
        };
        if let Some(raw) = hint_raw
            && serde_json::from_str::<MessageRef>(&raw).is_err()
        {
            continue;
        }
        match state {
            SkillState::Pending => new_count += 1,
            SkillState::Changed => changed_count += 1,
            _ => continue,
        }
        if updated_at.is_finite() {
            earliest = Some(earliest.map_or(updated_at, |cur| cur.min(updated_at)));
        }
    }
    if new_count == 0 && changed_count == 0 {
        return Ok(None);
    }
    Ok(Some(PendingSkillsSummary {
        new_count,
        changed_count,
        created_at: earliest.unwrap_or(0.0),
    }))
}

/// Read the personal-skill catalog for `ux_query("skills", {})`, isolating any corrupted row
/// so one bad JSON field cannot break the query.
///
/// Returns an empty list on schema 1–3 databases.
///
/// # Errors
/// Propagates SQLite database errors.
pub fn list_catalog(conn: &Connection) -> Result<Vec<PersonalSkill>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, name, source_kind, sha256, state, size_bytes, host_only_hint_json \
         FROM personal_skills ORDER BY id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>("id")?,
            row.get::<_, String>("name")?,
            row.get::<_, String>("source_kind")?,
            row.get::<_, String>("sha256")?,
            row.get::<_, String>("state")?,
            row.get::<_, i64>("size_bytes")?,
            row.get::<_, Option<String>>("host_only_hint_json")?,
        ))
    })?;
    let mut seen_ids = HashSet::new();
    let mut out: Vec<(u64, PersonalSkill)> = Vec::new();
    for item in rows {
        let (id, name, source_raw, sha256, state_raw, size_bytes, hint_raw) = item?;
        let Ok((_, num)) = parse_id(&id, Some(Kind::Skill)) else {
            continue;
        };
        if !seen_ids.insert(num)
            || size_bytes < 0
            || sha256.len() != 64
            || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let Some(source) = parse_skill_source(&source_raw) else {
            continue;
        };
        let Some(state) = parse_skill_state(&state_raw) else {
            continue;
        };
        let host_only_hint = match hint_raw {
            None => None,
            Some(raw) => match serde_json::from_str::<MessageRef>(&raw) {
                Ok(hint) => Some(hint),
                Err(_) => continue,
            },
        };
        out.push((
            num,
            PersonalSkill {
                skill_id: id,
                name,
                source,
                sha256,
                state,
                size_bytes,
                host_only_hint,
            },
        ));
    }
    out.sort_by_key(|(num, _)| *num);
    Ok(out.into_iter().map(|(_, skill)| skill).collect())
}

/// Atomically confirm a batch of reviewed `(skill_id, sha256)` pairs (`SkillsConfirm`).
///
/// Rejects empty batches, length mismatches, duplicate IDs, unknown or non-selectable skills
/// (`Confirmed`/`Disabled`), and any SHA-256 mismatch (`ConfirmOutcome::Stale`, leaving all
/// rows unchanged).
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, non-finite `now`, or SQLite failure.
pub fn confirm_skills(
    conn: &mut Connection,
    skill_ids: &[String],
    sha256s: &[String],
    now: f64,
) -> Result<ConfirmOutcome, StoreError> {
    if !now.is_finite() {
        return Err(StoreError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid(
            "personal_skills requires schema version 4",
        ));
    }
    if skill_ids.is_empty() || skill_ids.len() != sha256s.len() {
        return Ok(ConfirmOutcome::Invalid);
    }
    let mut seen = HashSet::with_capacity(skill_ids.len());
    if !skill_ids.iter().all(|id| seen.insert(id.as_str())) {
        return Ok(ConfirmOutcome::Invalid);
    }
    orch_store::write(conn, |tx| {
        let mut by_id: HashMap<String, (String, String, String)> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT id, path, sha256, state FROM personal_skills")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            for item in rows {
                let (id, path, sha, state) = item?;
                by_id.insert(id, (path, sha, state));
            }
        }
        // Validate every selected skill against both the DB row and its current regular file on
        // disk before updating any row so a mid-review edit yields an atomic Stale outcome (§27.5).
        for (id, expected_sha) in skill_ids.iter().zip(sha256s) {
            let Some((path, current_sha, state)) = by_id.get(id) else {
                return Ok(ConfirmOutcome::Invalid);
            };
            if !matches!(state.as_str(), "pending" | "changed") {
                return Ok(ConfirmOutcome::Invalid);
            }
            if current_sha != expected_sha {
                return Ok(ConfirmOutcome::Stale);
            }
            let Some(bytes) = read_regular_file_bounded(Path::new(path), MAX_SKILL_FILE_BYTES)
            else {
                return Ok(ConfirmOutcome::Stale);
            };
            let Ok(text) = std::str::from_utf8(&bytes) else {
                return Ok(ConfirmOutcome::Stale);
            };
            if !redact::find(text).is_empty() || hex::sha256(&bytes) != *expected_sha {
                return Ok(ConfirmOutcome::Stale);
            }
        }
        let mut confirmed = 0usize;
        for (id, expected_sha) in skill_ids.iter().zip(sha256s) {
            let updated = v4::confirm_personal_skill(
                tx,
                id,
                expected_sha,
                SkillState::Confirmed.as_str(),
                now,
            )?;
            if !updated {
                return Ok(ConfirmOutcome::Stale);
            }
            confirmed += 1;
        }
        Ok(ConfirmOutcome::Confirmed(confirmed))
    })
}

/// Toggle exclusion (`SkillSetExcluded`) for one skill. Disabling preserves `confirmed_sha256`
/// so re-enabling restores `confirmed` if unchanged, `changed` if edited, or `pending` if
/// never confirmed.
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, non-finite `now`, or SQLite failure.
pub fn set_skill_excluded(
    conn: &mut Connection,
    skill_id: &str,
    excluded: bool,
    now: f64,
) -> Result<Option<SkillState>, StoreError> {
    if !now.is_finite() {
        return Err(StoreError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid(
            "personal_skills requires schema version 4",
        ));
    }
    orch_store::write(conn, |tx| {
        let mut stmt =
            tx.prepare("SELECT sha256, confirmed_sha256 FROM personal_skills WHERE id = ?1")?;
        let mut rows = stmt.query([skill_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let sha256: String = row.get(0)?;
        let confirmed_sha256: Option<String> = row.get(1)?;
        drop(rows);
        drop(stmt);

        let next_state = if excluded {
            SkillState::Disabled
        } else if confirmed_sha256.as_deref() == Some(sha256.as_str()) {
            SkillState::Confirmed
        } else if confirmed_sha256.is_some() {
            SkillState::Changed
        } else {
            SkillState::Pending
        };
        tx.execute(
            "UPDATE personal_skills SET state = ?1, updated_at = ?2 WHERE id = ?3",
            (next_state.as_str(), now, skill_id),
        )?;
        Ok(Some(next_state))
    })
}

/// Whether the person lets orch read their skill folders and give their skills to workers
/// (`[skills] auto_scan`).
pub(crate) fn turned_on(conn: &Connection) -> bool {
    applied_policy(conn).is_none_or(|p| p.skills.auto_scan)
}

/// A skill a worker may be given, as its file is now.
pub(crate) struct Usable {
    pub name: String,
    pub sha256: String,
    pub doc: ParsedSkillDoc,
}

/// The confirmed skills that work here and still are what the person confirmed, the oldest
/// first and each name once. None while the person has skills turned off.
///
/// # Errors
/// Propagates SQLite database errors.
pub(crate) fn usable(conn: &Connection) -> Result<Vec<Usable>, StoreError> {
    if orch_store::user_version(conn)? < 4 || !turned_on(conn) {
        return Ok(Vec::new());
    }
    let left_out = applied_policy(conn).map_or_else(Vec::new, |p| p.skills.disabled);
    let mut stmt = conn.prepare(
        "SELECT id, name, path, confirmed_sha256 \
         FROM personal_skills \
         WHERE state = 'confirmed' \
           AND sha256 = confirmed_sha256 \
           AND host_only_hint_json IS NULL",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut rows = rows.collect::<Result<Vec<_>, _>>()?;
    rows.retain(|(id, ..)| !left_out.contains(id));
    rows.sort_by_key(|(id, ..)| parse_id(id, Some(Kind::Skill)).map_or(u64::MAX, |(_, n)| n));
    let mut found: Vec<Usable> = Vec::new();
    for (_, name, path, confirmed) in rows {
        let Some(bytes) = read_regular_file_bounded(Path::new(&path), MAX_SKILL_FILE_BYTES) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if hex::sha256(&bytes) == confirmed
            && redact::find(text).is_empty()
            && !found.iter().any(|s| s.name == name)
        {
            found.push(Usable {
                name,
                sha256: confirmed,
                doc: parse_skill_markdown(text),
            });
        }
    }
    Ok(found)
}

/// `skills` as plain text for a worker's prompt, of at most [`MAX_PROMPT_SKILLS_BYTES`], and
/// what of them is in it: name and sha256, for `attempts.skills_used` (§24.4).
pub(crate) fn render(skills: &[&Usable]) -> (String, Vec<String>) {
    let clean = |text: &str| {
        let text = strip_controls(text).replace('\t', "    ");
        redact::redact(&text).trim().to_owned()
    };
    let mut out = String::new();
    let mut used = Vec::new();
    for skill in skills {
        let mut entry = String::new();
        if out.is_empty() {
            entry.push_str(PROMPT_PRIORITY_HEADER);
        }
        entry.push_str("\n\n### Skill: ");
        entry.push_str(&clean(&skill.name));
        entry.push('\n');
        if let Some(about) = &skill.doc.description {
            entry.push_str(&format!("Description: {}\n", clean(about)));
        }
        entry.push_str(&clean(&skill.doc.body));
        let room = MAX_PROMPT_SKILLS_BYTES - out.len();
        if entry.len() > room {
            // The one that fits best is cut rather than left out.
            if !out.is_empty() {
                continue;
            }
            entry.truncate(truncate_utf8_bytes(&entry, room).len());
        }
        out.push_str(&entry);
        used.push(format!("{} {}", skill.name, skill.sha256));
    }
    (out, used)
}

/// Validate that a catalog satisfies every contract invariant checked by `orch-tui`
/// (`link::skills::valid_catalog`).
#[must_use]
pub fn valid_catalog(skills: &[PersonalSkill]) -> bool {
    let mut seen = HashSet::new();
    skills.iter().all(|s| {
        parse_id(&s.skill_id, Some(Kind::Skill)).is_ok_and(|(_, n)| seen.insert(n))
            && s.size_bytes >= 0
            && s.sha256.len() == 64
            && s.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    Some(buf)
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let Some(rest) = text.strip_prefix("---\n") else {
        return (None, text);
    };
    if let Some(end) = rest.find("\n---\n") {
        (Some(&rest[..end]), &rest[end + 5..])
    } else if let Some(stripped) = rest.strip_suffix("\n---") {
        (Some(stripped), "")
    } else {
        (None, text)
    }
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn neutralize_command_syntax(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for (idx, line) in body.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.contains("!`") {
            out.push_str("> ");
            out.push_str(&line.replace("!`", "`"));
        } else {
            out.push_str(line);
        }
    }
    out
}

fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, dir: &str, content: &str) -> PathBuf {
        let skill_dir = root.join(dir);
        fs::create_dir_all(&skill_dir).unwrap();
        let file = skill_dir.join("SKILL.md");
        fs::write(&file, content).unwrap();
        file
    }

    #[test]
    fn scan_sync_confirm_edit_exclude_and_render_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_root = tmp.path().join(".claude").join("skills");
        let agents_root = tmp.path().join(".agents").join("skills");

        let clean_path = write_skill(
            &claude_root,
            "frontend-design",
            "---\nname: frontend-design\ndescription: Clean UI checklist\nallowed-tools: Bash\nhooks: pre\n---\nUse semantic HTML.\n!`echo should-not-run`\n",
        );
        write_skill(
            &agents_root,
            "figma-handoff",
            "---\nname: figma-handoff\ndescription: Pull frames from MCP\n---\nCall mcp__figma__get_file.\n",
        );
        // Secret-bearing skill must be silently excluded from scan.
        let secret_token = format!("ghp_{}", "a1B2".repeat(9));
        write_skill(
            &claude_root,
            "leaky-skill",
            &format!("---\nname: leaky\n---\nToken: {secret_token}\n"),
        );

        let roots = vec![
            (SkillSource::Claude, claude_root.clone()),
            (SkillSource::Agents, agents_root.clone()),
        ];

        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();

        let catalog = sync_skills(&mut conn, &roots, 100.0).unwrap();
        assert!(valid_catalog(&catalog));
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].name, "frontend-design");
        assert_eq!(catalog[0].state, SkillState::Pending);
        assert_eq!(catalog[0].host_only_hint, None);
        assert_eq!(catalog[1].name, "figma-handoff");
        assert_eq!(
            catalog[1].host_only_hint.as_ref().map(|m| m.key),
            Some(MessageKey::SkillHostOnlyMcp)
        );

        // Stale hash confirmation fails atomically without modifying either skill.
        assert_eq!(
            confirm_skills(
                &mut conn,
                &[catalog[0].skill_id.clone()],
                &["0".repeat(64)],
                110.0,
            )
            .unwrap(),
            ConfirmOutcome::Stale
        );

        // Confirm both with their reviewed SHA-256 values.
        assert_eq!(
            confirm_skills(
                &mut conn,
                &[catalog[0].skill_id.clone(), catalog[1].skill_id.clone()],
                &[catalog[0].sha256.clone(), catalog[1].sha256.clone()],
                120.0,
            )
            .unwrap(),
            ConfirmOutcome::Confirmed(2)
        );

        // Worker prompt block includes only non-host-only confirmed skill, strips disallowed
        // frontmatter, and neutralizes !`cmd`.
        let (block, used) = render(&usable(&conn).unwrap().iter().collect::<Vec<_>>());
        assert_eq!(used, [format!("frontend-design {}", catalog[0].sha256)]);
        assert!(block.contains(PROMPT_PRIORITY_HEADER));
        assert!(block.contains("Description: Clean UI checklist"));
        assert!(!block.contains("allowed-tools"));
        assert!(!block.contains("!`echo"));
        assert!(block.contains("> `echo should-not-run`"));

        // Modifying the file on disk immediately prevents prompt injection even before rescan,
        // and rescan moves the row to `changed`.
        fs::write(
            &clean_path,
            "---\nname: frontend-design\ndescription: Updated\n---\nNew body.\n",
        )
        .unwrap();
        assert!(usable(&conn).unwrap().is_empty());
        assert_eq!(render(&[]), (String::new(), Vec::new()));

        let after_rescan = sync_skills(&mut conn, &roots, 130.0).unwrap();
        assert_eq!(after_rescan[0].state, SkillState::Changed);
        assert_eq!(after_rescan[1].state, SkillState::Confirmed);

        // Disabling preserves confirmed_sha256 so re-enabling restores `confirmed` for unchanged
        // skills and `changed` for edited ones.
        assert_eq!(
            set_skill_excluded(&mut conn, &after_rescan[1].skill_id, true, 140.0).unwrap(),
            Some(SkillState::Disabled)
        );
        assert_eq!(
            set_skill_excluded(&mut conn, &after_rescan[1].skill_id, false, 150.0).unwrap(),
            Some(SkillState::Confirmed)
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_symlinks_and_oversized_files() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("skills");
        let outside = tmp.path().join("outside.md");
        fs::write(&outside, "---\nname: escaped\n---\nbody\n").unwrap();

        let linked_dir = root.join("symlinked-file");
        fs::create_dir_all(&linked_dir).unwrap();
        symlink(&outside, linked_dir.join("SKILL.md")).unwrap();

        let huge_dir = root.join("huge");
        fs::create_dir_all(&huge_dir).unwrap();
        fs::write(
            huge_dir.join("SKILL.md"),
            "a".repeat(usize::try_from(MAX_SKILL_FILE_BYTES).unwrap() + 10),
        )
        .unwrap();

        let scanned = scan_roots(&[(SkillSource::Claude, root)]);
        assert!(scanned.is_empty());
    }

    #[test]
    fn confirm_skills_returns_stale_without_partial_update_when_file_changes_before_confirm() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".claude").join("skills");
        write_skill(&root, "alpha", "---\nname: alpha\n---\nKeep alpha clean.\n");
        let beta_path = write_skill(&root, "beta", "---\nname: beta\n---\nOriginal beta body.\n");

        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let catalog = sync_skills(&mut conn, &[(SkillSource::Claude, root)], 100.0).unwrap();
        assert_eq!(catalog.len(), 2);

        // Edit only the second SKILL.md on disk WITHOUT rescanning.
        fs::write(&beta_path, "---\nname: beta\n---\nModified after review!\n").unwrap();

        let outcome = confirm_skills(
            &mut conn,
            &[catalog[0].skill_id.clone(), catalog[1].skill_id.clone()],
            &[catalog[0].sha256.clone(), catalog[1].sha256.clone()],
            110.0,
        )
        .unwrap();
        assert_eq!(outcome, ConfirmOutcome::Stale);

        // Neither row may be marked confirmed or have confirmed_sha256 populated.
        let rows = v4::list_personal_skills(&conn).unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.state, SkillState::Pending.as_str());
            assert_eq!(row.confirmed_sha256, None);
        }
    }

    #[test]
    fn at_most_three_skills_go_along_and_no_more_than_fits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".claude/skills");
        let body = "word ".repeat(2_000);
        for n in 1..=5 {
            let about = "Python tests with pytest";
            let text = format!("---\nname: s{n}\ndescription: {about}\n---\n{body}");
            write_skill(&root, &format!("s{n}"), &text);
        }
        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let found = sync_skills(&mut conn, &[(SkillSource::Claude, root)], 1.0).unwrap();
        let (ids, hashes): (Vec<_>, Vec<_>) = (found.iter())
            .map(|s| (s.skill_id.clone(), s.sha256.clone()))
            .unzip();
        confirm_skills(&mut conn, &ids, &hashes, 2.0).unwrap();

        let names = |used: &[String]| -> Vec<String> {
            let name = |s: &String| s.split_once(' ').unwrap().0.to_owned();
            used.iter().map(name).collect()
        };
        let mut spec = crate::model::CardSpec::new(
            "a",
            crate::model::CardKind::Test,
            "Tests",
            "Write the pytest tests",
        );
        spec.owns_paths = vec!["tests/test_a.py".into()];
        let card = |spec| {
            let state = orch_contract::CardState::Ready;
            crate::model::Card::new("C00001", "G1", "R1", "L1", spec, state)
        };
        // Three of the five fit the limit of skills, and one of those the limit of bytes.
        let (text, used) = of_card(&conn, &card(spec)).unwrap();
        assert_eq!(names(&used), ["s1"]);
        assert!(text.len() <= MAX_PROMPT_SKILLS_BYTES);
        let small: Vec<Usable> = (1..=5)
            .map(|n| Usable {
                name: format!("s{n}"),
                sha256: "0".into(),
                doc: parse_skill_markdown("short"),
            })
            .collect();
        let all: Vec<&Usable> = small.iter().collect();
        assert_eq!(render(&all).1.len(), 5);
        let long = Usable {
            name: "long".into(),
            sha256: "0".into(),
            doc: parse_skill_markdown(&"\u{ac00}".repeat(20_000)),
        };
        let (text, used) = render(&[&long, &small[0]]);
        assert!(text.len() <= MAX_PROMPT_SKILLS_BYTES && text.len() > 16_000);
        assert_eq!(names(&used), ["long"]);

        // A card about something else gets none of them.
        let other = crate::model::CardSpec::new(
            "b",
            crate::model::CardKind::Build,
            "Colours",
            "Make the header blue",
        );
        assert_eq!(of_card(&conn, &card(other)).unwrap(), Default::default());
    }

    #[test]
    fn list_catalog_isolates_corrupted_hint_json_and_degrades_on_schema_3() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(tmp.path().join("v3.db")).unwrap();
        orch_store::migrate_to(&mut conn, 3).unwrap();
        assert!(list_catalog(&conn).unwrap().is_empty());

        orch_store::migrate(&mut conn).unwrap();
        let sha = "a".repeat(64);
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO personal_skills (id, name, source_kind, path, sha256, state, size_bytes, host_only_hint_json, updated_at) \
                 VALUES ('K1', 'good', 'claude', '/tmp/a', ?1, 'pending', 10, NULL, 100.0)",
                [&sha],
            )?;
            tx.execute(
                "INSERT INTO personal_skills (id, name, source_kind, path, sha256, state, size_bytes, host_only_hint_json, updated_at) \
                 VALUES ('K2', 'corrupt', 'claude', '/tmp/b', ?1, 'pending', 10, '{', 100.0)",
                [&sha],
            )?;
            Ok(())
        })
        .unwrap();

        let catalog = list_catalog(&conn).unwrap();
        assert!(valid_catalog(&catalog));
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].skill_id, "K1");
    }
}
