//! The settings screen's `settings_set`, `settings_set_list` and `settings_pin` (DESIGN §23.3,
//! §27.5): the engine writes the one value, list or pin into the control folder's
//! `policy.toml` and applies the folder as `orch policy apply` does ([`super::apply`]), so the
//! change is a policy snapshot like any other. A pin goes under `[parser.pins]`, and the
//! automatic choice takes the role's pin away.
//!
//! [`act`] runs after the confirm gate, which asked with the grade the request's row shows
//! ([`crate::uxview::settings::setting_change`]). It changes only a folder that is the bundle
//! applied last: a folder with edits not yet applied, or never applied, is `conflict`, so that
//! a settings change never carries those edits in with it. It turns down what
//! [`crate::uxview::settings::refusal`] turns down before the modal, against the policy in force
//! when it runs, and writes nothing then.
//!
//! The file keeps its comments and order ([`crate::policy::edit`]); a change that could not
//! keep them (a section written without its `[section]` header, for one) is `refused` and
//! writes nothing, for the person to make in the file and apply. The file is read again just
//! before it is replaced: one saved since the plan is `conflict`, and their text stays. It is
//! replaced whole through a file beside it, so a reader sees the old text or the new one. That
//! file is made for the one write, under a name no file has: a file already beside it is
//! someone else's and stays.
//! When the apply then records nothing, the old text goes back, unless the file changed again
//! in the meantime.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, JudgeDiversity, MessageKey, RoleRouteView, Scalar,
    SettingKey,
};
use orch_store::Connection;

use super::apply::{Applied, ApplyFailure, apply, plan};
use crate::control::{done, rejected};
use crate::policy::edit;
use crate::policy::snapshot::bundle_hash;
use crate::uxview::settings::{SettingsInputs, refusal, setting_rows};

const POLICY: &str = "policy.toml";
/// The start of the name of the file beside `policy.toml` while it is replaced; the process id
/// and a count follow. The bundle reader lists it as ignored.
const POLICY_NEW: &str = ".policy.toml.new";
/// The names tried for one write before it gives up: so many files there are not its own.
const NAMES_TRIED: u64 = 16;
/// The count of the names this process has tried.
static NAMES: AtomicU64 = AtomicU64::new(0);

/// `key`'s table and key in `policy.toml`: its wire name, as `quota.human_reserve_pct`.
fn file_path(key: SettingKey) -> Option<(String, String)> {
    let name = serde_json::to_value(key).ok()?;
    let (section, key) = name.as_str()?.split_once('.')?;
    Some((section.to_owned(), key.to_owned()))
}

/// Where a settings request writes in `policy.toml`: `key` in the table at `tables`, set to
/// `value` or taken away.
#[derive(Debug, PartialEq)]
struct Place {
    tables: Vec<String>,
    key: String,
    value: Option<toml::Value>,
}

/// `None` for an action that is not a settings change, `Some(None)` for one with no place or
/// value in the file.
fn place(params: &ActionParams) -> Option<Option<Place>> {
    let at = |key, value| {
        file_path(key).map(|(section, key)| Place {
            tables: vec![section],
            key,
            value: Some(value),
        })
    };
    Some(match params {
        ActionParams::SettingsSet { key, value } => toml_value(value).and_then(|v| at(*key, v)),
        ActionParams::SettingsSetList { key, values } => {
            let list = values.iter().cloned().map(toml::Value::String).collect();
            at(*key, toml::Value::Array(list))
        }
        ActionParams::SettingsPin { role, offering_id } => {
            file_path(SettingKey::ParserPins).map(|(section, name)| Place {
                tables: vec![section, name],
                key: role.clone(),
                value: offering_id.clone().map(toml::Value::String),
            })
        }
        _ => return None,
    })
}

fn toml_value(value: &Scalar) -> Option<toml::Value> {
    Some(match value {
        Scalar::Str(s) => toml::Value::String(s.clone()),
        Scalar::Int(i) => toml::Value::Integer(*i),
        Scalar::Float(f) => toml::Value::Float(*f),
        Scalar::Bool(b) => toml::Value::Boolean(*b),
        Scalar::Null => return None,
    })
}

/// Replaces `path` with `text` through a file beside it that only this write makes, with its
/// permission bits less what the umask takes. The folder was applied, so they hold no group or
/// other write bit for the bundle reader to refuse.
pub(super) fn replace(path: &Path, text: &str) -> io::Result<()> {
    replace_through(path, text, &NAMES)
}

fn replace_through(path: &Path, text: &str, names: &AtomicU64) -> io::Result<()> {
    let mode = fs::symlink_metadata(path)?.permissions().mode() & 0o777;
    let (new, file) = create_beside(path, mode, names)?;
    let written = write_then_rename(file, text, &new, path);
    if written.is_err() {
        // The file made above, and no other.
        let _ = fs::remove_file(&new);
    }
    written
}

/// Makes a file beside `path` under a [`POLICY_NEW`] name no file has. A name taken is left as
/// it is and the next is tried, up to [`NAMES_TRIED`].
fn create_beside(path: &Path, mode: u32, names: &AtomicU64) -> io::Result<(PathBuf, File)> {
    let mut tried = 0;
    loop {
        let n = names.fetch_add(1, Ordering::Relaxed);
        let new = path.with_file_name(format!("{POLICY_NEW}.{}.{n}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&new)
        {
            Ok(file) => return Ok((new, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tried + 1 < NAMES_TRIED => {
                tried += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

fn write_then_rename(mut file: File, text: &str, new: &Path, path: &Path) -> io::Result<()> {
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(new, path)
}

/// Reads `path` as a regular file without following a link, so a link swapped in after the
/// plan is treated as a conflict rather than followed or replaced.
enum CurrentPolicy {
    Text(String),
    Conflict,
}

fn read_current(path: &Path) -> io::Result<CurrentPolicy> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(CurrentPolicy::Conflict);
        }
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::EISDIR));
    }
    if !meta.is_file() {
        return Ok(CurrentPolicy::Conflict);
    }
    let mut text = String::new();
    match file.read_to_string(&mut text) {
        Ok(_) => Ok(CurrentPolicy::Text(text)),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(CurrentPolicy::Conflict),
        Err(e) => Err(e),
    }
}

/// Puts `old` back in `path` when it still holds `ours`.
fn put_back(path: &Path, ours: &str, old: &str) -> io::Result<()> {
    if matches!(read_current(path)?, CurrentPolicy::Text(text) if text == ours) {
        replace(path, old)?;
    }
    Ok(())
}

/// Whether `params` asks for the value already in force in `inputs`, regardless of how the
/// TOML file spells it (single vs double quotes, omitted default, multi-line array layout).
fn already_applied(inputs: &SettingsInputs<'_>, params: &ActionParams) -> bool {
    let rows = setting_rows(inputs);
    match params {
        ActionParams::SettingsSet { key, value } => rows
            .iter()
            .find(|r| r.key == *key)
            .is_some_and(|r| r.value == *value),
        ActionParams::SettingsSetList { key, values } => rows
            .iter()
            .find(|r| r.key == *key)
            .is_some_and(|r| r.list == *values),
        ActionParams::SettingsPin { role, offering_id } => rows
            .iter()
            .find(|r| r.key == SettingKey::ParserPins)
            .is_some_and(|r| r.map.get(role) == offering_id.as_ref()),
        _ => false,
    }
}

/// The answer to the apply of the written file: `done` when it is recorded, and as
/// [`super::apply::act`] answers a failure.
fn answer(
    id: String,
    applied: Result<Applied, ApplyFailure>,
) -> Result<ActionResponse, ApplyFailure> {
    match applied {
        Ok(_) => Ok(done(id)),
        Err(ApplyFailure::Stale { .. }) => Ok(rejected(id, "conflict", MessageKey::ErrorConflict)),
        Err(ApplyFailure::Refused(_)) => {
            Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest))
        }
        Err(e) => Err(e),
    }
}

/// What the routes give now, that the screen's rows were built with.
#[derive(Clone, Copy, Debug)]
pub struct Live<'a> {
    /// The judge diversity of the verify routes.
    pub judge: JudgeDiversity,
    /// Each role's offerings in order: the pins a role can take.
    pub roles: &'a [RoleRouteView],
    /// The vendors connected: the ones a save order can name.
    pub vendors: &'a [String],
}

/// Answers a `settings_set`, `settings_set_list` or `settings_pin` action on the control folder
/// `dir`. `None` for any other action.
///
/// `done` when the change is applied, or was in force (then nothing is recorded); `rejected`
/// with `conflict` when the folder is not the bundle applied last, before or while it is
/// written; `rejected` as [`refusal`] answers with what `live` gives; `rejected` with `refused`
/// for a change that would lose the file's comments or order; `rejected` with `bad_request` for
/// a bundle the apply refuses, such as a pin the routes file does not offer.
///
/// # Errors
/// A folder or file that cannot be read or written, or a database failure, for the socket to
/// answer `internal`. The old text is put back when it was replaced.
pub fn act(
    conn: &mut Connection,
    dir: &Path,
    req: &ActionRequest,
    live: Live<'_>,
    now: f64,
) -> Option<Result<ActionResponse, ApplyFailure>> {
    let place = place(&req.params)?;
    Some(set(conn, dir, req, live, place, now))
}

fn set(
    conn: &mut Connection,
    dir: &Path,
    req: &ActionRequest,
    live: Live<'_>,
    place: Option<Place>,
    now: f64,
) -> Result<ActionResponse, ApplyFailure> {
    match stage(conn, dir, req, live, place)? {
        Next::Answer(r) => Ok(*r),
        Next::Write(staged) => write(conn, dir, staged, now),
    }
}

/// Sets `run.mode = "unattended"` and applies it: the last step of the promotion (§23.2), the
/// one way into that mode. Answers as [`act`] does.
///
/// # Errors
/// As [`act`].
pub fn set_unattended(
    conn: &mut Connection,
    dir: &Path,
    id: String,
    now: f64,
) -> Result<ActionResponse, ApplyFailure> {
    let place = place(&ActionParams::SettingsSet {
        key: SettingKey::RunMode,
        value: Scalar::Str("unattended".to_owned()),
    });
    set_at(conn, dir, id, place.flatten(), now)
}

/// Names the kept webhook address in `[alerts]` and applies it (step 4 of the promotion).
/// Answers as [`act`] does.
///
/// # Errors
/// As [`act`].
pub fn set_webhook(
    conn: &mut Connection,
    dir: &Path,
    id: String,
    account: &str,
    now: f64,
) -> Result<ActionResponse, ApplyFailure> {
    let place = Place {
        tables: vec!["alerts".to_owned()],
        key: "webhook_url_keychain_ref".to_owned(),
        value: Some(account.into()),
    };
    set_at(conn, dir, id, Some(place), now)
}

fn set_at(
    conn: &mut Connection,
    dir: &Path,
    id: String,
    place: Option<Place>,
    now: f64,
) -> Result<ActionResponse, ApplyFailure> {
    let before = match plan(conn, dir) {
        Ok(p) if p.changed => return Ok(conflict(id)),
        Ok(p) => p,
        Err(ApplyFailure::Refused(_)) => {
            return Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest));
        }
        Err(e) => return Err(e),
    };
    match rewrite(id, before.files, place) {
        Next::Answer(r) => Ok(*r),
        Next::Write(staged) => write(conn, dir, staged, now),
    }
}

/// A `policy.toml` text to write over the one the plan read.
#[derive(Debug)]
struct Staged {
    id: String,
    /// The folder's files as planned, with the new text in place.
    files: BTreeMap<String, String>,
    old: String,
    new: String,
}

/// What a request comes to before anything is written.
#[derive(Debug)]
enum Next {
    Answer(Box<ActionResponse>),
    Write(Staged),
}

impl Next {
    fn answer(r: ActionResponse) -> Self {
        Self::Answer(Box::new(r))
    }
}

fn conflict(id: String) -> ActionResponse {
    rejected(id, "conflict", MessageKey::ErrorConflict)
}

fn stage(
    conn: &Connection,
    dir: &Path,
    req: &ActionRequest,
    live: Live<'_>,
    place: Option<Place>,
) -> Result<Next, ApplyFailure> {
    let id = req.request_id.clone();
    let bad = |id| {
        Ok(Next::answer(rejected(
            id,
            "bad_request",
            MessageKey::ErrorBadRequest,
        )))
    };
    let before = match plan(conn, dir) {
        Ok(p) => p,
        Err(ApplyFailure::Refused(_)) => return bad(id),
        Err(e) => return Err(e),
    };
    if before.changed {
        return Ok(Next::answer(conflict(id)));
    }
    let inputs = SettingsInputs {
        policy: &before.config.policy,
        roles: live.roles,
        vendors: live.vendors,
    };
    if let Some(down) = refusal(&inputs, live.judge, req) {
        return Ok(Next::answer(rejected(id, down.code(), down.message())));
    }
    if already_applied(&inputs, &req.params) {
        return Ok(Next::answer(done(id)));
    }
    Ok(rewrite(id, before.files, place))
}

/// The folder's `files` with `place` changed in `policy.toml`, or the answer when there is
/// nothing to write or the change cannot be made.
fn rewrite(id: String, mut files: BTreeMap<String, String>, place: Option<Place>) -> Next {
    let bad = |id| Next::answer(rejected(id, "bad_request", MessageKey::ErrorBadRequest));
    let Some(place) = place else {
        return bad(id);
    };
    let old = files.get(POLICY).cloned().unwrap_or_default();
    let tables: Vec<&str> = place.tables.iter().map(String::as_str).collect();
    let Ok(edited) = edit::set_in(&old, &tables, &place.key, place.value.as_ref()) else {
        return bad(id);
    };
    if edited.text == old {
        return Next::answer(done(id));
    }
    if !edited.kept_layout {
        return Next::answer(rejected(id, "refused", MessageKey::ErrorRefused));
    }
    files.insert(POLICY.to_owned(), edited.text.clone());
    Next::Write(Staged {
        id,
        files,
        old,
        new: edited.text,
    })
}

/// Writes `staged` and applies the folder, unless the file is no longer the text the plan read.
fn write(
    conn: &mut Connection,
    dir: &Path,
    staged: Staged,
    now: f64,
) -> Result<ActionResponse, ApplyFailure> {
    let Staged {
        id,
        files,
        old,
        new,
    } = staged;
    let path = dir.join(POLICY);
    // Saved since the plan, taken away, or swapped for a link: theirs stays, and nothing is applied.
    match read_current(&path) {
        Ok(CurrentPolicy::Text(text)) if text == old => {}
        Ok(CurrentPolicy::Text(_) | CurrentPolicy::Conflict) => return Ok(conflict(id)),
        Err(e) => return Err(ApplyFailure::Io(e)),
    }
    replace(&path, &new).map_err(ApplyFailure::Io)?;
    let applied = apply(conn, dir, &bundle_hash(&files), now);
    if applied.is_err() {
        put_back(&path, &new, &old).map_err(ApplyFailure::Io)?;
    }
    answer(id, applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::apply::tests::{ROUTES, db, folder, rows};
    use orch_contract::ids::Kind;
    use orch_contract::{ActionStatus, Expect, TargetRef};
    use std::os::unix::fs::MetadataExt as _;

    const TEMPLATE: &str = include_str!("../../templates/control/policy.toml");
    const HOSTS: &str = "[hosts.mac]\nkind = 'mac'\n";

    /// A folder with the onboarding `policy.toml`, applied once.
    fn applied(db: &mut Connection) -> tempfile::TempDir {
        let dir = folder(HOSTS, ROUTES);
        fs::write(dir.path().join(POLICY), TEMPLATE).unwrap();
        let hash = plan(db, dir.path()).unwrap().hash;
        apply(db, dir.path(), &hash, 1.0).unwrap();
        dir
    }

    fn request(key: SettingKey, value: Scalar) -> ActionRequest {
        let params = ActionParams::SettingsSet { key, value };
        ActionRequest {
            request_id: "r1".to_string(),
            action: params.action(),
            item_id: None,
            target: None,
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        }
    }

    /// The roles of [`ROUTES`] as the routes give them, and two vendors.
    fn live(judge: JudgeDiversity) -> Live<'static> {
        static ROLES: std::sync::LazyLock<Vec<RoleRouteView>> = std::sync::LazyLock::new(|| {
            let claude = "claude.claude_plan.critic.max";
            [
                ("plan", vec![claude]),
                ("build", vec![claude]),
                // The last is an offering the screen shows but the routes file does not have.
                (
                    "verify",
                    vec![
                        claude,
                        "agy.google_plan.other.none",
                        "codex.codex_chatgpt.writer.high",
                    ],
                ),
            ]
            .into_iter()
            .map(|(role, order)| RoleRouteView {
                role: role.into(),
                order: order.into_iter().map(str::to_owned).collect(),
                active: Vec::new(),
                models: Vec::new(),
                skipped: Vec::new(),
                running_attempts: 0,
            })
            .collect()
        });
        static VENDORS: std::sync::LazyLock<Vec<String>> =
            std::sync::LazyLock::new(|| vec!["anthropic".into(), "google".into()]);
        Live {
            judge,
            roles: &ROLES,
            vendors: &VENDORS,
        }
    }

    fn with(params: ActionParams) -> ActionRequest {
        let mut req = request(SettingKey::UiLocale, Scalar::Null);
        req.action = params.action();
        req.params = params;
        req
    }

    /// A folder with `policy` as its `policy.toml`, applied once.
    fn applied_with(db: &mut Connection, policy: &str) -> tempfile::TempDir {
        let dir = folder(HOSTS, ROUTES);
        fs::write(dir.path().join(POLICY), policy).unwrap();
        let hash = plan(db, dir.path()).unwrap().hash;
        apply(db, dir.path(), &hash, 1.0).unwrap();
        dir
    }

    fn staged(db: &Connection, dir: &Path, key: SettingKey, value: Scalar) -> Staged {
        let req = request(key, value);
        let place = place(&req.params).unwrap();
        match stage(db, dir, &req, live(JudgeDiversity::CrossVendor), place).unwrap() {
            Next::Write(s) => s,
            Next::Answer(r) => panic!("{r:?}"),
        }
    }

    fn code(r: &ActionResponse) -> (ActionStatus, Option<&str>) {
        (r.status, r.error.as_ref().map(|e| e.code.as_str()))
    }

    fn run(db: &mut Connection, dir: &Path, req: &ActionRequest) -> (ActionStatus, Option<String>) {
        let r = act(db, dir, req, live(JudgeDiversity::CrossVendor), 9.0)
            .unwrap()
            .unwrap();
        assert_eq!(r.request_id, "r1");
        assert!(r.result.is_none());
        (r.status, r.error.map(|e| e.code))
    }

    fn snapshots(db: &Connection) -> Vec<String> {
        rows(db, "SELECT count(*) || '' FROM policy_snapshots")
    }

    fn text(dir: &Path) -> String {
        fs::read_to_string(dir.join(POLICY)).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The names in `dir` that start as the file `policy.toml` is replaced through, sorted.
    fn beside(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(POLICY_NEW))
            .collect();
        names.sort();
        names
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    const DONE: (ActionStatus, Option<String>) = (ActionStatus::Done, None);

    #[test]
    fn a_value_goes_into_the_file_and_is_applied() {
        let mut db = db();
        let dir = applied(&mut db);
        let was = mode(&dir.path().join(POLICY));
        use SettingKey as K;

        let req = request(K::HumanReservePct, Scalar::Int(30));
        assert_eq!(run(&mut db, dir.path(), &req), DONE);
        assert_eq!(
            text(dir.path()),
            TEMPLATE.replacen("human_reserve_pct = 20 ", "human_reserve_pct = 30 ", 1),
            "only the value changes, the comments stay"
        );
        assert_eq!(snapshots(&db), ["2"]);
        let now = plan(&db, dir.path()).unwrap();
        assert!(!now.changed, "the file written is the bundle applied");
        assert_eq!(now.config.policy.quota.human_reserve_pct, 30);

        // A key the file lacks, in a table it lacks.
        let req = request(K::SeedGuardrails, Scalar::Str("light".into()));
        assert_eq!(run(&mut db, dir.path(), &req), DONE);
        assert!(text(dir.path()).ends_with("\n[seed]\nguardrails = \"light\"\n"));
        assert_eq!(snapshots(&db), ["3"]);

        // The value in force: nothing to write or record, so the file is the same file.
        let before = text(dir.path());
        let inode = |dir: &Path| fs::metadata(dir.join(POLICY)).unwrap().ino();
        let was_file = inode(dir.path());
        let req = request(K::HumanReservePct, Scalar::Int(30));
        assert_eq!(run(&mut db, dir.path(), &req), DONE);
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (before, vec!["3".to_string()])
        );
        assert_eq!(inode(dir.path()), was_file);

        assert_eq!(mode(&dir.path().join(POLICY)), was);
        assert_eq!(beside(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_refused_request_writes_nothing() {
        let mut db = db();
        let dir = applied(&mut db);
        use SettingKey as K;
        let bad = (ActionStatus::Rejected, Some("bad_request".to_string()));
        let conflict = (ActionStatus::Rejected, Some("conflict".to_string()));

        let mut aimed = request(K::HumanReservePct, Scalar::Int(30));
        aimed.target = Some(TargetRef::new(Kind::Card, "C00001").unwrap());
        for req in [
            aimed,
            // Not a step and not the value in force.
            request(K::CreditsApiDailyCapUsd, Scalar::Float(7.0)),
            // A list key takes `settings_set_list`.
            request(K::QuotaSaveOrder, Scalar::Str("google".into())),
        ] {
            assert_eq!(run(&mut db, dir.path(), &req), bad, "{:?}", req.params);
        }
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (TEMPLATE.to_string(), vec!["1".to_string()])
        );

        // What the screen offers but the engine does not take now: the switch to unattended is
        // the wizard's, and `main` needs a second judge.
        let refused = (ActionStatus::Rejected, Some("refused".to_string()));
        let req = request(K::RunMode, Scalar::Str("unattended".into()));
        assert_eq!(run(&mut db, dir.path(), &req), refused);
        let main = request(K::LandingDefault, Scalar::Str("main".into()));
        let r = act(
            &mut db,
            dir.path(),
            &main,
            live(JudgeDiversity::SingleModel),
            9.0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.error.map(|e| e.code).as_deref(), Some("refused"));
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (TEMPLATE.to_string(), vec!["1".to_string()])
        );

        // An edit not yet applied would be carried in with the setting.
        fs::write(dir.path().join("rubrics/strict.md"), "y\n").unwrap();
        let req = request(K::HumanReservePct, Scalar::Int(30));
        assert_eq!(run(&mut db, dir.path(), &req), conflict);
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (TEMPLATE.to_string(), vec!["1".to_string()])
        );

        // A folder never applied, and one the apply refuses.
        let mut fresh = self::db();
        let never = folder(HOSTS, ROUTES);
        assert_eq!(run(&mut fresh, never.path(), &req), conflict);
        let refused = folder(HOSTS, "[roles.plan]\n");
        assert_eq!(run(&mut fresh, refused.path(), &req), bad);
        assert_eq!(snapshots(&fresh), ["0"]);

        let mut other = request(K::HumanReservePct, Scalar::Int(30));
        other.params = ActionParams::Pause {
            scope: "all".to_string(),
            target: None,
        };
        assert!(
            act(
                &mut db,
                dir.path(),
                &other,
                live(JudgeDiversity::CrossVendor),
                9.0
            )
            .is_none()
        );
    }

    #[test]
    fn a_failed_apply_puts_the_old_text_back() {
        let mut db = db();
        let dir = applied(&mut db);
        db.execute_batch(
            "CREATE TRIGGER no_snapshot BEFORE INSERT ON policy_snapshots \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
        let req = request(SettingKey::HumanReservePct, Scalar::Int(30));
        let got = act(
            &mut db,
            dir.path(),
            &req,
            live(JudgeDiversity::CrossVendor),
            9.0,
        )
        .unwrap();
        assert!(matches!(got, Err(ApplyFailure::Store(_))), "{got:?}");
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (TEMPLATE.to_string(), vec!["1".to_string()])
        );

        // An unreadable folder is an error too, with nothing written.
        let rubrics = dir.path().join("rubrics");
        fs::set_permissions(&rubrics, fs::Permissions::from_mode(0o000)).unwrap();
        let got = act(
            &mut db,
            dir.path(),
            &req,
            live(JudgeDiversity::CrossVendor),
            9.0,
        )
        .unwrap();
        fs::set_permissions(&rubrics, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(got, Err(ApplyFailure::Io(_))), "{got:?}");
        assert_eq!(text(dir.path()), TEMPLATE);
    }

    #[test]
    fn the_file_is_replaced_whole_and_put_back_only_over_its_own_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(POLICY);
        fs::write(&path, "old\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        // A file beside it that no write made, under the name a write once used: it stays.
        let draft = dir.path().join(POLICY_NEW);
        fs::write(&draft, "independent draft\n").unwrap();
        replace(&path, "new\n").unwrap();
        assert_eq!(read(&path), "new\n");
        let now = mode(&path);
        assert_eq!(now & !0o640, 0, "never wider than it was: {now:o}");
        assert_eq!(
            now & 0o600,
            0o600,
            "still the owner's to read and write: {now:o}"
        );
        assert_eq!(beside(dir.path()), [POLICY_NEW]);
        assert_eq!(read(&draft), "independent draft\n");

        put_back(&path, "new\n", "old\n").unwrap();
        assert_eq!(read(&path), "old\n");
        fs::write(&path, "theirs\n").unwrap();
        put_back(&path, "new\n", "old\n").unwrap();
        assert_eq!(read(&path), "theirs\n");
        assert_eq!(beside(dir.path()), [POLICY_NEW]);

        // A file it cannot make leaves the others as they were.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let got = replace(&path, "x\n");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(got.is_err());
        assert_eq!(read(&path), "theirs\n");
        assert_eq!(beside(dir.path()), [POLICY_NEW]);
        assert_eq!(read(&draft), "independent draft\n");
        // One it made but could not move into place goes; the one beside it stays.
        let folder = dir.path().join("sub");
        fs::create_dir(&folder).unwrap();
        let aside = folder.join("policy.toml");
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join("x"), "x\n").unwrap();
        fs::write(folder.join(POLICY_NEW), "independent draft\n").unwrap();
        assert!(replace(&aside, "x\n").is_err());
        assert_eq!(beside(&folder), [POLICY_NEW]);
        assert_eq!(read(&folder.join(POLICY_NEW)), "independent draft\n");
    }

    /// A name a file already has is not this write's: that file is left as it is and the next
    /// name is tried. When every name it may try is taken, it gives up and leaves them all.
    #[test]
    fn a_name_taken_is_left_and_the_next_tried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(POLICY);
        fs::write(&path, "old\n").unwrap();
        let name = |n: u64| format!("{POLICY_NEW}.{}.{n}", std::process::id());
        for n in [0, 1] {
            fs::write(dir.path().join(name(n)), "theirs\n").unwrap();
        }
        let names = AtomicU64::new(0);
        replace_through(&path, "new\n", &names).unwrap();
        assert_eq!(read(&path), "new\n");
        assert_eq!(names.load(Ordering::Relaxed), 3);
        assert_eq!(beside(dir.path()), [name(0), name(1)]);

        let names = AtomicU64::new(100);
        let taken: Vec<String> = (100..100 + NAMES_TRIED).map(name).collect();
        for t in &taken {
            fs::write(dir.path().join(t), "theirs\n").unwrap();
        }
        let got = replace_through(&path, "x\n", &names);
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(names.load(Ordering::Relaxed), 100 + NAMES_TRIED);
        assert_eq!(read(&path), "new\n");
        for t in taken.iter().chain(&[name(0), name(1)]) {
            assert_eq!(read(&dir.path().join(t)), "theirs\n", "{t}");
        }
        assert_eq!(beside(dir.path()).len(), 2 + taken.len());
        // The next name is free.
        replace_through(&path, "x\n", &names).unwrap();
        assert_eq!(read(&path), "x\n");
        assert_eq!(beside(dir.path()).len(), 2 + taken.len());
    }

    /// A file the person keeps beside `policy.toml`, under the name a write once used: a
    /// settings change leaves it, and so does one refused as a conflict (Team B, #192).
    #[test]
    fn a_file_kept_beside_the_policy_stays() {
        let mut db = db();
        let dir = applied(&mut db);
        let draft = dir.path().join(POLICY_NEW);
        fs::write(&draft, "independent draft\n").unwrap();
        assert!(
            !plan(&db, dir.path()).unwrap().changed,
            "the bundle reader ignores it"
        );
        let req = request(SettingKey::HumanReservePct, Scalar::Int(30));
        assert_eq!(run(&mut db, dir.path(), &req), DONE);
        assert_eq!(snapshots(&db), ["2"]);
        let now = plan(&db, dir.path()).unwrap();
        assert_eq!(now.config.policy.quota.human_reserve_pct, 30);
        assert_eq!(read(&draft), "independent draft\n");
        assert_eq!(beside(dir.path()), [POLICY_NEW]);

        // An edit not yet applied: `conflict`, the policy and the file beside it as they were.
        fs::write(dir.path().join("rubrics/strict.md"), "y\n").unwrap();
        let before = text(dir.path());
        let req = request(SettingKey::HumanReservePct, Scalar::Int(50));
        let conflict = (ActionStatus::Rejected, Some("conflict".to_string()));
        assert_eq!(run(&mut db, dir.path(), &req), conflict);
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (before, vec!["2".to_string()])
        );
        assert_eq!(read(&draft), "independent draft\n");
        assert_eq!(beside(dir.path()), [POLICY_NEW]);
    }

    #[test]
    fn an_apply_that_records_nothing_answers_as_control_apply_does() {
        let code = |r: Result<ActionResponse, ApplyFailure>| {
            let r = r.unwrap();
            (r.status, r.error.map(|e| (e.code, e.message.key)))
        };
        let stale = ApplyFailure::Stale {
            planned: "a".into(),
            found: "b".into(),
        };
        assert_eq!(
            code(answer("r1".into(), Err(stale))),
            (
                ActionStatus::Rejected,
                Some(("conflict".to_string(), MessageKey::ErrorConflict))
            )
        );
        assert_eq!(
            code(answer("r1".into(), Err(ApplyFailure::Refused(Vec::new())))),
            (
                ActionStatus::Rejected,
                Some(("bad_request".to_string(), MessageKey::ErrorBadRequest))
            )
        );
        let recorded = Applied::Recorded {
            snapshot_id: 2,
            hash: "h".into(),
        };
        assert_eq!(
            code(answer("r1".into(), Ok(recorded))),
            (ActionStatus::Done, None)
        );
        let io = io::Error::other("x");
        assert!(matches!(
            answer("r1".into(), Err(ApplyFailure::Io(io))),
            Err(ApplyFailure::Io(_))
        ));
    }

    #[test]
    fn every_single_value_key_names_its_place_in_the_file() {
        use SettingKey as K;
        assert_eq!(
            file_path(K::HumanReservePct),
            Some(("quota".to_string(), "human_reserve_pct".to_string()))
        );
        assert_eq!(
            file_path(K::CreditsApiDailyCapUsd),
            Some(("credits".to_string(), "api_daily_cap_usd".to_string()))
        );
        assert_eq!(toml_value(&Scalar::Null), None);
        assert_eq!(
            toml_value(&Scalar::Float(0.7)),
            Some(toml::Value::Float(0.7))
        );
        assert_eq!(
            toml_value(&Scalar::Bool(true)),
            Some(toml::Value::Boolean(true))
        );
    }

    #[test]
    fn a_list_and_a_pin_go_into_the_file_and_the_automatic_choice_takes_the_pin_away() {
        let mut db = db();
        let dir = applied(&mut db);
        let list = |values: &[&str]| {
            with(ActionParams::SettingsSetList {
                key: SettingKey::QuotaSaveOrder,
                values: values.iter().map(|v| (*v).to_owned()).collect(),
            })
        };
        let pin = |role: &str, id: Option<&str>| {
            with(ActionParams::SettingsPin {
                role: role.into(),
                offering_id: id.map(str::to_owned),
            })
        };

        assert_eq!(
            run(&mut db, dir.path(), &list(&["google", "anthropic"])),
            DONE
        );
        assert_eq!(
            text(dir.path()),
            TEMPLATE.replacen(
                "[quota]\n",
                "[quota]\nsave_order = [\"google\", \"anthropic\"]\n",
                1
            )
        );
        let now = plan(&db, dir.path()).unwrap();
        assert_eq!(now.config.policy.quota.save_order, ["google", "anthropic"]);
        assert_eq!(snapshots(&db), ["2"]);

        let agy = "agy.google_plan.other.none";
        assert_eq!(run(&mut db, dir.path(), &pin("verify", Some(agy))), DONE);
        let pinned = text(dir.path());
        assert!(pinned.ends_with(&format!("\n[parser.pins]\nverify = \"{agy}\"\n")));
        let now = plan(&db, dir.path()).unwrap();
        assert_eq!(
            now.config.policy.parser.pins,
            [("verify".to_string(), agy.to_string())].into()
        );
        assert_eq!(snapshots(&db), ["3"]);

        assert_eq!(run(&mut db, dir.path(), &pin("verify", None)), DONE);
        assert_eq!(
            text(dir.path()),
            pinned.replacen(&format!("verify = \"{agy}\"\n"), "", 1)
        );
        assert!(
            plan(&db, dir.path())
                .unwrap()
                .config
                .policy
                .parser
                .pins
                .is_empty()
        );
        assert_eq!(snapshots(&db), ["4"]);

        // No pin to take away, and the list in force: nothing to write or record.
        let before = text(dir.path());
        assert_eq!(run(&mut db, dir.path(), &pin("build", None)), DONE);
        assert_eq!(
            run(&mut db, dir.path(), &list(&["google", "anthropic"])),
            DONE
        );
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (before, vec!["4".to_string()])
        );
    }

    #[test]
    fn a_list_or_pin_its_row_does_not_offer_writes_nothing() {
        let mut db = db();
        let dir = applied(&mut db);
        let bad = (ActionStatus::Rejected, Some("bad_request".to_string()));
        let list = |values: &[&str]| {
            with(ActionParams::SettingsSetList {
                key: SettingKey::QuotaSaveOrder,
                values: values.iter().map(|v| (*v).to_owned()).collect(),
            })
        };
        let pin = |role: &str, id: &str| {
            with(ActionParams::SettingsPin {
                role: role.into(),
                offering_id: Some(id.to_owned()),
            })
        };
        for req in [
            list(&["google", "google"]),
            list(&["openai"]),
            pin("build", "agy.google_plan.other.none"),
            pin("chore", "claude.claude_plan.critic.max"),
            // Offered on the screen, but not by the routes file: the apply refuses it.
            pin("verify", "codex.codex_chatgpt.writer.high"),
        ] {
            assert_eq!(run(&mut db, dir.path(), &req), bad, "{:?}", req.params);
            assert_eq!(text(dir.path()), TEMPLATE, "{:?}", req.params);
        }
        assert_eq!(snapshots(&db), ["1"]);
        assert!(!dir.path().join(POLICY_NEW).exists());
    }

    #[test]
    fn each_settings_request_names_its_place_in_the_file() {
        use SettingKey as K;
        let at = |tables: &[&str], key: &str, value| {
            Some(Some(Place {
                tables: tables.iter().map(|t| (*t).to_owned()).collect(),
                key: key.into(),
                value,
            }))
        };
        let s = |v: &str| toml::Value::String(v.into());
        assert_eq!(
            place(&ActionParams::SettingsSet {
                key: K::HumanReservePct,
                value: Scalar::Int(5),
            }),
            at(
                &["quota"],
                "human_reserve_pct",
                Some(toml::Value::Integer(5))
            )
        );
        assert_eq!(
            place(&ActionParams::SettingsSet {
                key: K::HumanReservePct,
                value: Scalar::Null,
            }),
            Some(None)
        );
        assert_eq!(
            place(&ActionParams::SettingsSetList {
                key: K::QuotaSaveOrder,
                values: vec!["google".into()],
            }),
            at(
                &["quota"],
                "save_order",
                Some(toml::Value::Array(vec![s("google")]))
            )
        );
        assert_eq!(
            place(&ActionParams::SettingsPin {
                role: "verify".into(),
                offering_id: Some("x".into()),
            }),
            at(&["parser", "pins"], "verify", Some(s("x")))
        );
        assert_eq!(
            place(&ActionParams::SettingsPin {
                role: "verify".into(),
                offering_id: None,
            }),
            at(&["parser", "pins"], "verify", None)
        );
        assert_eq!(
            place(&ActionParams::Pause {
                scope: "all".into(),
                target: None,
            }),
            None
        );
    }

    #[test]
    fn a_file_saved_since_the_plan_stays_and_nothing_is_applied() {
        let mut db = db();
        let dir = applied(&mut db);
        let path = dir.path().join(POLICY);
        let conflict = (ActionStatus::Rejected, Some("conflict"));
        let theirs = format!("{TEMPLATE}# theirs\n");

        let s = staged(
            &db,
            dir.path(),
            SettingKey::HumanReservePct,
            Scalar::Int(30),
        );
        fs::write(&path, &theirs).unwrap();
        let r = write(&mut db, dir.path(), s, 9.0).unwrap();
        assert_eq!(code(&r), conflict);
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (theirs, vec!["1".to_string()])
        );

        // Taken away since the plan.
        fs::write(&path, TEMPLATE).unwrap();
        let s = staged(
            &db,
            dir.path(),
            SettingKey::HumanReservePct,
            Scalar::Int(30),
        );
        fs::remove_file(&path).unwrap();
        let r = write(&mut db, dir.path(), s, 9.0).unwrap();
        assert_eq!(code(&r), conflict);
        assert!(!path.exists());
        assert_eq!(snapshots(&db), ["1"]);

        // Unreadable: the socket answers `internal`.
        fs::create_dir(&path).unwrap();
        fs::write(path.join("x"), "x\n").unwrap();
        let s = Staged {
            id: "r1".into(),
            files: BTreeMap::new(),
            old: TEMPLATE.into(),
            new: "x\n".into(),
        };
        assert!(matches!(
            write(&mut db, dir.path(), s, 9.0),
            Err(ApplyFailure::Io(_))
        ));
        assert_eq!(snapshots(&db), ["1"]);
    }

    #[test]
    fn a_change_that_would_lose_the_layout_writes_nothing() {
        let mut db = db();
        // A section written without its header.
        let policy = "credits.api_daily_cap_usd = 5.0 # a daily budget\n";
        let dir = applied_with(&mut db, policy);
        let refused = (ActionStatus::Rejected, Some("refused".to_string()));
        let req = request(SettingKey::AllowApiFallback, Scalar::Bool(true));
        assert_eq!(run(&mut db, dir.path(), &req), refused);
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (policy.to_string(), vec!["1".to_string()])
        );
        assert_eq!(beside(dir.path()), Vec::<String>::new());

        // A value that is there is replaced where it stands, its comment kept.
        let req = request(SettingKey::CreditsApiDailyCapUsd, Scalar::Float(2.0));
        assert_eq!(run(&mut db, dir.path(), &req), DONE);
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (
                "credits.api_daily_cap_usd = 2.0 # a daily budget\n".to_string(),
                vec!["2".to_string()]
            )
        );
    }

    #[test]
    fn reselecting_an_applied_value_leaves_the_file_and_snapshots_untouched() {
        for (ui_line, ask, expect_rewrite, want_snaps) in [
            ("locale = 'ko' # retain\n", "ko", false, vec!["1"]),
            ("locale = \"ko\" # retain\n", "ko", false, vec!["1"]),
            ("", "auto", false, vec!["1"]),
            ("locale = 'ko'\n", "en", true, vec!["2"]),
        ] {
            let mut db = db();
            let policy = TEMPLATE.replace("[ui]\n", &format!("[ui]\n{ui_line}"));
            let dir = applied_with(&mut db, &policy);
            let req = request(SettingKey::UiLocale, Scalar::Str(ask.into()));
            assert_eq!(run(&mut db, dir.path(), &req), DONE, "{ui_line:?} -> {ask}");
            assert_eq!(snapshots(&db), want_snaps, "{ui_line:?} -> {ask}");
            if expect_rewrite {
                assert_ne!(text(dir.path()), policy);
                assert_eq!(
                    plan(&db, dir.path()).unwrap().config.policy.ui.locale,
                    crate::policy::schema::LocaleSetting::En
                );
            } else {
                assert_eq!(text(dir.path()), policy, "{ui_line:?} -> {ask}");
            }
        }
    }

    #[test]
    fn interior_array_comments_are_preserved_or_refused() {
        let with_comment = TEMPLATE.replace(
            "[quota]\n",
            "[quota]\nsave_order = [\n  \"google\", # keep me\n  \"anthropic\",\n] # after array\n",
        );
        let list_req = |values: &[&str]| ActionRequest {
            request_id: "r1".into(),
            action: orch_contract::ActionKind::SettingsSetList,
            item_id: None,
            target: None,
            params: ActionParams::SettingsSetList {
                key: SettingKey::QuotaSaveOrder,
                values: values.iter().map(|s| (*s).to_string()).collect(),
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        };
        let refused = (ActionStatus::Rejected, Some("refused".to_string()));

        // Same order: Done, original bytes and single snapshot kept.
        let mut db1 = db();
        let dir1 = applied_with(&mut db1, &with_comment);
        assert_eq!(
            run(&mut db1, dir1.path(), &list_req(&["google", "anthropic"])),
            DONE
        );
        assert_eq!(text(dir1.path()), with_comment);
        assert_eq!(snapshots(&db1), ["1"]);

        // Reversed order with an interior comment: refused, file and DB untouched.
        let mut db2 = db();
        let dir2 = applied_with(&mut db2, &with_comment);
        assert_eq!(
            run(&mut db2, dir2.path(), &list_req(&["anthropic", "google"])),
            refused
        );
        assert_eq!(text(dir2.path()), with_comment);
        assert_eq!(snapshots(&db2), ["1"]);

        // Without interior comments (trailing outside comment only): applied and outer comment kept.
        let without_interior = TEMPLATE.replace(
            "[quota]\n",
            "[quota]\nsave_order = [\"google\", \"anthropic\"] # after array\n",
        );
        let mut db3 = db();
        let dir3 = applied_with(&mut db3, &without_interior);
        assert_eq!(
            run(&mut db3, dir3.path(), &list_req(&["anthropic", "google"])),
            DONE
        );
        assert!(text(dir3.path()).contains("# after array"));
        assert_eq!(snapshots(&db3), ["2"]);
        assert_eq!(
            plan(&db3, dir3.path())
                .unwrap()
                .config
                .policy
                .quota
                .save_order,
            ["anthropic", "google"]
        );
    }

    #[test]
    fn a_symlink_swapped_in_before_write_is_a_conflict() {
        let mut db = db();
        let dir = applied(&mut db);
        let path = dir.path().join(POLICY);
        let target = dir.path().join("outside.toml");
        fs::write(&target, TEMPLATE).unwrap();
        let s = staged(
            &db,
            dir.path(),
            SettingKey::HumanReservePct,
            Scalar::Int(30),
        );
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let r = write(&mut db, dir.path(), s, 9.0).unwrap();
        assert_eq!(code(&r), (ActionStatus::Rejected, Some("conflict")));
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(read(&target), TEMPLATE);
        assert_eq!(snapshots(&db), ["1"]);
    }
}
