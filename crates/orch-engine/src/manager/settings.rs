//! The settings screen's `settings_set` (DESIGN §23.3, §27.5): the engine writes the one value
//! into the control folder's `policy.toml` and applies the folder as `orch policy apply` does
//! ([`super::apply`]), so the change is a policy snapshot like any other.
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
//! replaced whole through a file beside it, so a reader sees the old text or the new one.
//! When the apply then records nothing, the old text goes back, unless the file changed again
//! in the meantime.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, JudgeDiversity, MessageKey, Scalar, SettingKey,
};
use orch_store::Connection;

use super::apply::{Applied, ApplyFailure, apply, plan};
use crate::control::{done, rejected};
use crate::policy::edit;
use crate::policy::snapshot::bundle_hash;
use crate::uxview::settings::{SettingsInputs, refusal};

const POLICY: &str = "policy.toml";
/// Beside `policy.toml` while it is replaced. The bundle reader lists it as ignored.
const POLICY_NEW: &str = ".policy.toml.new";

/// `key`'s table and key in `policy.toml`: its wire name, as `quota.human_reserve_pct`.
fn file_path(key: SettingKey) -> Option<(String, String)> {
    let name = serde_json::to_value(key).ok()?;
    let (section, key) = name.as_str()?.split_once('.')?;
    Some((section.to_owned(), key.to_owned()))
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

/// Replaces `path` with `text` through [`POLICY_NEW`] beside it, with its permission bits less
/// what the umask takes. The folder was applied, so they hold no group or other write bit for
/// the bundle reader to refuse.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    let mode = fs::symlink_metadata(path)?.permissions().mode() & 0o777;
    let new = path.with_file_name(POLICY_NEW);
    match fs::remove_file(&new) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let written = write_then_rename(&new, mode, text, path);
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

fn write_then_rename(new: &Path, mode: u32, text: &str, path: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(new, path)
}

/// Puts `old` back in `path` when it still holds `ours`.
fn put_back(path: &Path, ours: &str, old: &str) -> io::Result<()> {
    if fs::read_to_string(path)? == ours {
        replace(path, old)?;
    }
    Ok(())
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

/// Answers a `settings_set` action on the control folder `dir`. `None` for any other action.
///
/// `done` when the value is applied, or was the value in force (then nothing is recorded);
/// `rejected` with `conflict` when the folder is not the bundle applied last, before or while
/// it is written; `rejected` as [`refusal`] answers under `judge`, the judge diversity the
/// routes give now; `rejected` with `refused` for a change that would lose the file's comments
/// or order; `rejected` with `bad_request` for a bundle the apply refuses.
///
/// # Errors
/// A folder or file that cannot be read or written, or a database failure, for the socket to
/// answer `internal`. The old text is put back when it was replaced.
pub fn act(
    conn: &mut Connection,
    dir: &Path,
    req: &ActionRequest,
    judge: JudgeDiversity,
    now: f64,
) -> Option<Result<ActionResponse, ApplyFailure>> {
    let ActionParams::SettingsSet { key, value } = &req.params else {
        return None;
    };
    Some(set(conn, dir, req, judge, *key, value, now))
}

fn set(
    conn: &mut Connection,
    dir: &Path,
    req: &ActionRequest,
    judge: JudgeDiversity,
    key: SettingKey,
    value: &Scalar,
    now: f64,
) -> Result<ActionResponse, ApplyFailure> {
    match stage(conn, dir, req, judge, key, value)? {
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
    judge: JudgeDiversity,
    key: SettingKey,
    value: &Scalar,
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
        roles: &[],
        vendors: &[],
    };
    if let Some(down) = refusal(&inputs, judge, req) {
        return Ok(Next::answer(rejected(id, down.code(), down.message())));
    }
    let (Some((section, name)), Some(new)) = (file_path(key), toml_value(value)) else {
        return bad(id);
    };
    let old = before.files.get(POLICY).cloned().unwrap_or_default();
    let Ok(edited) = edit::set(&old, &section, &name, &new) else {
        return bad(id);
    };
    if edited.text == old {
        return Ok(Next::answer(done(id)));
    }
    if !edited.kept_layout {
        let refused = rejected(id, "refused", MessageKey::ErrorRefused);
        return Ok(Next::answer(refused));
    }
    let mut files = before.files;
    files.insert(POLICY.to_owned(), edited.text.clone());
    Ok(Next::Write(Staged {
        id,
        files,
        old,
        new: edited.text,
    }))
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
    // Saved since the plan, or taken away: theirs stays, and nothing is applied.
    match fs::read_to_string(&path) {
        Ok(text) if text == old => {}
        Ok(_) => return Ok(conflict(id)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(conflict(id)),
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

    /// A folder with `policy` as its `policy.toml`, applied once.
    fn applied_with(db: &mut Connection, policy: &str) -> tempfile::TempDir {
        let dir = folder(HOSTS, ROUTES);
        fs::write(dir.path().join(POLICY), policy).unwrap();
        let hash = plan(db, dir.path()).unwrap().hash;
        apply(db, dir.path(), &hash, 1.0).unwrap();
        dir
    }

    fn staged(db: &Connection, dir: &Path, key: SettingKey, value: Scalar) -> Staged {
        let req = request(key, value.clone());
        match stage(db, dir, &req, JudgeDiversity::CrossVendor, key, &value).unwrap() {
            Next::Write(s) => s,
            Next::Answer(r) => panic!("{r:?}"),
        }
    }

    fn code(r: &ActionResponse) -> (ActionStatus, Option<&str>) {
        (r.status, r.error.as_ref().map(|e| e.code.as_str()))
    }

    fn run(db: &mut Connection, dir: &Path, req: &ActionRequest) -> (ActionStatus, Option<String>) {
        let r = act(db, dir, req, JudgeDiversity::CrossVendor, 9.0)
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
        assert!(!dir.path().join(POLICY_NEW).exists());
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
        let r = act(&mut db, dir.path(), &main, JudgeDiversity::SingleModel, 9.0)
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
                JudgeDiversity::CrossVendor,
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
        let got = act(&mut db, dir.path(), &req, JudgeDiversity::CrossVendor, 9.0).unwrap();
        assert!(matches!(got, Err(ApplyFailure::Store(_))), "{got:?}");
        assert_eq!(
            (text(dir.path()), snapshots(&db)),
            (TEMPLATE.to_string(), vec!["1".to_string()])
        );

        // An unreadable folder is an error too, with nothing written.
        let rubrics = dir.path().join("rubrics");
        fs::set_permissions(&rubrics, fs::Permissions::from_mode(0o000)).unwrap();
        let got = act(&mut db, dir.path(), &req, JudgeDiversity::CrossVendor, 9.0).unwrap();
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
        // A file left by a run that stopped halfway.
        fs::write(dir.path().join(POLICY_NEW), "left\n").unwrap();
        replace(&path, "new\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        let now = mode(&path);
        assert_eq!(now & !0o640, 0, "never wider than it was: {now:o}");
        assert_eq!(
            now & 0o600,
            0o600,
            "still the owner's to read and write: {now:o}"
        );
        assert!(!dir.path().join(POLICY_NEW).exists());

        put_back(&path, "new\n", "old\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "old\n");
        fs::write(&path, "theirs\n").unwrap();
        put_back(&path, "new\n", "old\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs\n");

        // A file it cannot write leaves nothing beside it.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let got = replace(&path, "x\n");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(got.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs\n");
        // Nor does one it wrote but could not move into place.
        let folder = dir.path().join("sub");
        fs::create_dir(&folder).unwrap();
        let aside = folder.join("policy.toml");
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join("x"), "x\n").unwrap();
        assert!(replace(&aside, "x\n").is_err());
        assert!(!folder.join(POLICY_NEW).exists());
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
        assert!(!dir.path().join(POLICY_NEW).exists());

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
}
