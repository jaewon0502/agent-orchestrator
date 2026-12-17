//! `hosts.toml` (DESIGN §17.1, §19.2; port of the v4 reference `src/orch/control/schema.py`:
//! `parse_hosts`).
//!
//! The places a card's work may run: the manager's own Mac, a local Docker, an SSH VM, or a
//! Docker on that VM. Only a `mac` place is on unless turned off; every other kind is off
//! unless `enabled = true` (§19.2). The keys a place may hold depend on its kind (P1a-DEFAULT:
//! `ssh_target` on a `mac` place is a problem).
//!
//! The reader reports into the same [`Problem`] list as [`super::schema`], with its rules.
//! Places come in key order, where the reference keeps the file's; so does the list of `mac`
//! places when there are two or more.
//!
//! Planned difference from the reference (PORT_DEFECTS.md P4b-18): a `nan` or an infinity is
//! [`read_toml`]'s problem, and the key holding one is not read. The reference took NaN as a
//! `memory_gib_hint` and a `usd_per_hour` (its checks are `<= 0` and `< 0`) and an infinity
//! as either.
//!
//! [`read_toml`]: super::schema::read_toml

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use toml::{Table, Value};

use super::routes::alias_name;
use super::schema::{
    At, HOSTS, Problem, ProblemKind, Type, is_concurrency_key, push, typed, unknown_keys,
};

/// The kinds of place (§17.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostKind {
    /// The manager's own machine: at most one.
    Mac,
    DockerLocal,
    SshVm,
    DockerRemote,
}

impl HostKind {
    /// Every kind, in the reference's order.
    pub const ALL: [HostKind; 4] = [
        HostKind::Mac,
        HostKind::DockerLocal,
        HostKind::SshVm,
        HostKind::DockerRemote,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            HostKind::Mac => "mac",
            HostKind::DockerLocal => "docker_local",
            HostKind::SshVm => "ssh_vm",
            HostKind::DockerRemote => "docker_remote",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<HostKind> {
        HostKind::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// Runs its work in an R2 image.
    #[must_use]
    pub fn is_docker(self) -> bool {
        matches!(self, HostKind::DockerLocal | HostKind::DockerRemote)
    }

    /// Reached over SSH.
    #[must_use]
    pub fn is_remote(self) -> bool {
        matches!(self, HostKind::SshVm | HostKind::DockerRemote)
    }

    /// The keys a place of this kind may hold, in the reference's order.
    #[must_use]
    pub fn keys(self) -> &'static [&'static str] {
        match self {
            HostKind::Mac => &["kind", "enabled", "memory_gib_hint"],
            HostKind::DockerLocal => &["kind", "enabled", "memory_gib_hint", "r2_image"],
            HostKind::SshVm => &[
                "kind",
                "enabled",
                "memory_gib_hint",
                "ssh_target",
                "provider",
                "usd_per_hour",
                "spot",
                "managed",
                "parent",
                "agy_worker_users",
            ],
            HostKind::DockerRemote => &[
                "kind",
                "enabled",
                "memory_gib_hint",
                "r2_image",
                "ssh_target",
                "provider",
                "usd_per_hour",
                "spot",
                "managed",
                "parent",
                "agy_worker_users",
            ],
        }
    }
}

fn key_type(key: &str) -> Type {
    match key {
        "enabled" | "spot" | "managed" => Type::Bool,
        "memory_gib_hint" | "usd_per_hour" => Type::Float,
        "agy_worker_users" => Type::List,
        _ => Type::Str,
    }
}

/// One place of `hosts.toml`.
#[derive(Clone, Debug, PartialEq)]
pub struct HostConfig {
    pub id: String,
    pub kind: HostKind,
    /// A `mac` place is on unless turned off; every other kind is off unless turned on.
    pub enabled: bool,
    pub memory_gib_hint: Option<f64>,
    /// Docker kinds: the image the person built with their test tools.
    pub r2_image: Option<String>,
    /// Remote kinds.
    pub ssh_target: Option<String>,
    pub provider: Option<String>,
    pub usd_per_hour: Option<f64>,
    pub spot: bool,
    /// Only then may the manager make, start or stop the VM (P1c and later).
    pub managed: bool,
    /// Another place of the file this one runs on.
    pub parent: Option<String>,
    pub agy_worker_users: Vec<String>,
}

/// Python's `re.match` with a pattern ending in `$`: the `$` also matches before a final
/// newline. `re` here ends in `$` and no class of it holds a newline.
fn py_match(re: &Regex, text: &str) -> bool {
    re.is_match(text.strip_suffix('\n').unwrap_or(text))
}

/// An SSH destination or SSH config alias, never starting with `-` (no option), that the R2
/// runner also takes (no `%`, no leading `[`, at most 254 characters).
fn ssh_target(text: &str) -> bool {
    static TARGET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[A-Za-z0-9_][A-Za-z0-9._-]*@)?[A-Za-z0-9_\[][A-Za-z0-9._:\[\]-]*$")
            .expect("a fixed pattern")
    });
    static RUNNER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.@:\[\]-]{0,253}$").expect("a fixed pattern")
    });
    py_match(&TARGET, text) && py_match(&RUNNER, text)
}

/// A Docker image reference, `name[:tag][@digest]`, never starting with `-`.
fn image(text: &str) -> bool {
    static IMAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/:@-]*$").expect("a fixed pattern"));
    py_match(&IMAGE, text)
}

fn unix_user(text: &str) -> bool {
    static USER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").expect("a fixed pattern"));
    py_match(&USER, text)
}

/// `hosts.toml` from its tree ([`read_toml`]): `[hosts.<name>]` places. A place with a
/// problem is left out; a `parent` that is not another place of the file, and a second
/// `mac` place, are problems of the file.
///
/// [`read_toml`]: super::schema::read_toml
#[must_use]
pub fn parse_hosts(doc: &Table, problems: &mut Vec<Problem>) -> BTreeMap<String, HostConfig> {
    unknown_keys(HOSTS, "", doc, &["hosts"], problems);
    let mut out = BTreeMap::new();
    let empty = Value::Table(Table::new());
    let root = doc.get("hosts").unwrap_or(&empty);
    if !typed(
        HOSTS,
        At::Table("hosts".into()),
        root,
        Type::Table,
        problems,
    ) {
        return out;
    }
    let Some(root) = root.as_table() else {
        return out;
    };
    for (id, table) in root {
        let path = format!("hosts.{id}");
        if is_concurrency_key(id) {
            continue;
        }
        if !alias_name(id) {
            push(problems, HOSTS, At::Key(path), ProblemKind::BadHostName);
            continue;
        }
        if !typed(HOSTS, At::Table(path.clone()), table, Type::Table, problems) {
            continue;
        }
        let Some(table) = table.as_table() else {
            continue;
        };
        if let Some(host) = host(id, &path, table, problems) {
            out.insert(id.clone(), host);
        }
    }
    for h in out.values() {
        if let Some(parent) = &h.parent
            && (*parent == h.id || !out.contains_key(parent))
        {
            push(
                problems,
                HOSTS,
                At::Key(format!("hosts.{}.parent", h.id)),
                ProblemKind::BadParent {
                    got: parent.clone(),
                },
            );
        }
    }
    // P1a-DEFAULT: one `mac` place at most, the manager's own machine.
    let macs: Vec<String> = out
        .values()
        .filter(|h| h.kind == HostKind::Mac)
        .map(|h| h.id.clone())
        .collect();
    if macs.len() > 1 {
        push(
            problems,
            HOSTS,
            At::File,
            ProblemKind::TwoMacs { ids: macs },
        );
    }
    out
}

fn host(id: &str, path: &str, table: &Table, problems: &mut Vec<Problem>) -> Option<HostConfig> {
    let at = |key: &str| At::Key(format!("{path}.{key}"));
    let Some(kind) = table.get("kind") else {
        push(problems, HOSTS, at("kind"), ProblemKind::HostKindMissing);
        return None;
    };
    if !typed(HOSTS, at("kind"), kind, Type::Str, problems) {
        return None;
    }
    let kind_name = kind.as_str()?;
    let Some(kind) = HostKind::parse(kind_name) else {
        push(
            problems,
            HOSTS,
            at("kind"),
            ProblemKind::UnknownHostKind {
                got: kind_name.to_string(),
            },
        );
        return None;
    };
    let before = problems.len();
    unknown_keys(HOSTS, path, table, kind.keys(), problems);
    let mut values: BTreeMap<&str, Value> = BTreeMap::new();
    for &key in kind.keys() {
        if key == "kind" {
            continue;
        }
        let Some(v) = table.get(key) else {
            continue;
        };
        let ty = key_type(key);
        if !typed(HOSTS, at(key), v, ty, problems) {
            continue;
        }
        // A float key takes an integer as its float, as the reference's `float(v)` does.
        let v = match v {
            Value::Integer(i) if ty == Type::Float => Value::Float(*i as f64),
            other => other.clone(),
        };
        values.insert(key, v);
    }
    let float = |key: &str| values.get(key).and_then(Value::as_float);
    let text = |key: &str| values.get(key).and_then(Value::as_str);
    let flag = |key: &str| values.get(key).and_then(Value::as_bool);
    if float("memory_gib_hint").is_some_and(|f| f <= 0.0) {
        push(
            problems,
            HOSTS,
            at("memory_gib_hint"),
            ProblemKind::NotPositive,
        );
    }
    if float("usd_per_hour").is_some_and(|f| f < 0.0) {
        push(problems, HOSTS, at("usd_per_hour"), ProblemKind::Negative);
    }
    if kind.is_docker() {
        match text("r2_image") {
            None | Some("") => push(problems, HOSTS, at("r2_image"), ProblemKind::ImageMissing),
            Some(name) if !image(name) => push(
                problems,
                HOSTS,
                at("r2_image"),
                ProblemKind::BadImage {
                    got: name.to_string(),
                },
            ),
            Some(_) => {}
        }
    }
    let mut users: Vec<String> = Vec::new();
    if kind.is_remote() {
        match text("ssh_target") {
            None | Some("") => push(
                problems,
                HOSTS,
                at("ssh_target"),
                ProblemKind::SshTargetMissing,
            ),
            Some(target) if !ssh_target(target) => push(
                problems,
                HOSTS,
                at("ssh_target"),
                ProblemKind::BadSshTarget {
                    got: target.to_string(),
                },
            ),
            Some(_) => {}
        }
        let list = values
            .get("agy_worker_users")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let names: Option<Vec<&str>> = list
            .iter()
            .map(|u| u.as_str().filter(|u| unix_user(u)))
            .collect();
        match names {
            None => push(
                problems,
                HOSTS,
                at("agy_worker_users"),
                ProblemKind::BadUnixUsers,
            ),
            Some(names) => {
                if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
                    push(
                        problems,
                        HOSTS,
                        at("agy_worker_users"),
                        ProblemKind::DuplicateUnixUsers,
                    );
                }
                users = names.into_iter().map(str::to_string).collect();
            }
        }
    }
    if problems.len() > before {
        return None;
    }
    let some_text = |key: &str| text(key).filter(|t| !t.is_empty()).map(str::to_string);
    Some(HostConfig {
        id: id.to_string(),
        kind,
        enabled: flag("enabled").unwrap_or(kind == HostKind::Mac),
        memory_gib_hint: float("memory_gib_hint"),
        r2_image: text("r2_image").map(str::to_string),
        ssh_target: text("ssh_target").map(str::to_string),
        provider: some_text("provider"),
        usd_per_hour: float("usd_per_hour"),
        spot: flag("spot").unwrap_or(false),
        managed: flag("managed").unwrap_or(false),
        parent: some_text("parent"),
        agy_worker_users: users,
    })
}

#[cfg(test)]
mod tests {
    use super::super::schema::read_toml;
    use super::*;

    fn read(text: &str) -> (BTreeMap<String, HostConfig>, Vec<Problem>) {
        let mut problems = Vec::new();
        let doc = read_toml(HOSTS, text, &mut problems).expect("TOML");
        (parse_hosts(&doc, &mut problems), problems)
    }

    fn codes(problems: &[Problem]) -> Vec<(At, &'static str)> {
        let mut v: Vec<_> = problems
            .iter()
            .map(|p| (p.at.clone(), p.kind.code()))
            .collect();
        v.sort();
        v
    }

    fn key(path: &str) -> At {
        At::Key(path.to_string())
    }

    const GOOD: &str = "[hosts.mac]\nkind = \"mac\"\nmemory_gib_hint = 32\n\
        [hosts.local]\nkind = \"docker_local\"\nr2_image = \"orch-r2:latest\"\n\
        [hosts.vm1]\nkind = \"ssh_vm\"\nssh_target = \"me@vm1\"\nusd_per_hour = 0\n\
        provider = \"\"\nspot = true\nagy_worker_users = [\"agy1\", \"agy2\"]\n\
        [hosts.dr]\nkind = \"docker_remote\"\nr2_image = \"ghcr.io/me/r2@sha256:ab\"\n\
        ssh_target = \"me@[::1]\"\nparent = \"vm1\"\nenabled = true\nmanaged = true\n";

    #[test]
    fn a_good_file_and_its_defaults() {
        let (hosts, problems) = read(GOOD);
        assert_eq!(problems, vec![]);
        let ids: Vec<&str> = hosts.keys().map(String::as_str).collect();
        assert_eq!(ids, ["dr", "local", "mac", "vm1"]);
        assert_eq!(
            hosts["mac"],
            HostConfig {
                id: "mac".into(),
                kind: HostKind::Mac,
                enabled: true,
                memory_gib_hint: Some(32.0),
                r2_image: None,
                ssh_target: None,
                provider: None,
                usd_per_hour: None,
                spot: false,
                managed: false,
                parent: None,
                agy_worker_users: vec![],
            }
        );
        // Every kind but mac is off unless turned on; an empty provider is none.
        assert!(!hosts["local"].enabled && !hosts["vm1"].enabled && hosts["dr"].enabled);
        let vm = &hosts["vm1"];
        assert_eq!(
            (vm.usd_per_hour, vm.provider.as_deref(), vm.spot),
            (Some(0.0), None, true)
        );
        assert_eq!(vm.agy_worker_users, ["agy1", "agy2"]);
        assert_eq!(hosts["dr"].parent.as_deref(), Some("vm1"));
        assert!(hosts["dr"].managed);
        for kind in HostKind::ALL {
            assert_eq!(HostKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.keys()[..3], ["kind", "enabled", "memory_gib_hint"]);
        }
        assert_eq!(HostKind::parse("Mac"), None);
    }

    #[test]
    fn place_problems() {
        let (hosts, problems) = read(
            "notatable = 1\n[hosts.\"bad name\"]\nkind = \"mac\"\n\
             [hosts.slots]\nkind = \"mac\"\n\
             [hosts.nokind]\nenabled = true\n\
             [hosts.intkind]\nkind = 3\n\
             [hosts.vmx]\nkind = \"vm\"\n\
             [hosts.m]\nkind = \"mac\"\nssh_target = \"me@vm\"\nmemory_gib_hint = 0\n\
             [hosts.d]\nkind = \"docker_local\"\nr2_image = 4\n\
             [hosts.d2]\nkind = \"docker_local\"\nr2_image = \"-x\"\n\
             [hosts.v]\nkind = \"ssh_vm\"\nusd_per_hour = -1\nagy_worker_users = [\"Bob\"]\n\
             [hosts.v2]\nkind = \"ssh_vm\"\nssh_target = \"a%b\"\nagy_worker_users = [\"a\", \"a\"]\n\
             [hosts.v3]\nkind = \"ssh_vm\"\nssh_target = \"me@vm\\n\"\nagy_worker_users = [\"bob\\n\"]\n",
        );
        let want = {
            let mut want = vec![
                (key("hosts.bad name"), "bad_host_name"),
                (key("hosts.slots"), "concurrency_key"),
                (key("hosts.nokind.kind"), "host_kind_missing"),
                (key("hosts.intkind.kind"), "wrong_type"),
                (key("hosts.vmx.kind"), "unknown_host_kind"),
                (key("hosts.m.ssh_target"), "unknown_key"),
                (key("hosts.m.memory_gib_hint"), "not_positive"),
                // The reference reports a key of the wrong type as missing too.
                (key("hosts.d.r2_image"), "wrong_type"),
                (key("hosts.d.r2_image"), "image_missing"),
                (key("hosts.d2.r2_image"), "bad_image"),
                (key("hosts.v.usd_per_hour"), "negative"),
                (key("hosts.v.ssh_target"), "ssh_target_missing"),
                (key("hosts.v.agy_worker_users"), "bad_unix_users"),
                (key("hosts.v2.ssh_target"), "bad_ssh_target"),
                (key("hosts.v2.agy_worker_users"), "duplicate_unix_users"),
                (key("notatable"), "unknown_key"),
            ];
            want.sort();
            want
        };
        assert_eq!(codes(&problems), want);
        // `$` lets one final newline through, as the reference's `re.match` does.
        let ids: Vec<&str> = hosts.keys().map(String::as_str).collect();
        assert_eq!(ids, ["v3"]);
        assert_eq!(hosts["v3"].agy_worker_users, ["bob\n"]);
    }

    #[test]
    fn parents_and_macs_are_checked_across_the_file() {
        let (hosts, problems) = read(
            "[hosts.a]\nkind = \"mac\"\n[hosts.b]\nkind = \"mac\"\n\
             [hosts.v]\nkind = \"ssh_vm\"\nssh_target = \"x\"\nparent = \"v\"\n\
             [hosts.w]\nkind = \"ssh_vm\"\nssh_target = \"x\"\nparent = \"gone\"\n\
             [hosts.y]\nkind = \"ssh_vm\"\nssh_target = \"x\"\nparent = \"w\"\n\
             [hosts.z]\nkind = \"ssh_vm\"\nssh_target = \"x\"\nparent = \"\"\n",
        );
        assert_eq!(hosts.len(), 6, "a file problem leaves the places in");
        assert_eq!(hosts["z"].parent, None);
        let mut want = vec![
            Problem {
                file: HOSTS.into(),
                at: key("hosts.v.parent"),
                kind: ProblemKind::BadParent { got: "v".into() },
            },
            Problem {
                file: HOSTS.into(),
                at: key("hosts.w.parent"),
                kind: ProblemKind::BadParent { got: "gone".into() },
            },
            Problem {
                file: HOSTS.into(),
                at: At::File,
                kind: ProblemKind::TwoMacs {
                    ids: vec!["a".into(), "b".into()],
                },
            },
        ];
        let mut got = problems;
        let order = |p: &Problem| format!("{:?}", p.at);
        got.sort_by_key(order);
        want.sort_by_key(order);
        assert_eq!(got, want);
    }

    #[test]
    fn missing_file_part_and_wrong_root() {
        let (hosts, problems) = read("");
        assert!(hosts.is_empty() && problems.is_empty());
        let (_, problems) = read("hosts = 1\n");
        assert_eq!(
            codes(&problems),
            vec![(At::Table("hosts".into()), "wrong_type")]
        );
        let (_, problems) = read("[hosts]\nm = 1\n");
        assert_eq!(
            codes(&problems),
            vec![(At::Table("hosts.m".into()), "wrong_type")]
        );
    }

    #[test]
    fn targets_images_and_users() {
        for t in [
            "vm1",
            "me@vm1",
            "a.b-c_d@host.example:22",
            "me@[::1]",
            "_x",
            &"a".repeat(254),
            "vm\n",
        ] {
            assert!(ssh_target(t), "{t:?}");
        }
        for t in [
            "",
            "-oProxy",
            "[::1]",
            "a%b",
            "@x",
            "x@",
            "a@b@c",
            "[x@y",
            &"a".repeat(255),
            "vm\n\n",
            "é",
        ] {
            assert!(!ssh_target(t), "{t:?}");
        }
        for i in ["orch-r2", "ghcr.io/a/b:1@sha256:ff", "A9", "x\n"] {
            assert!(image(i), "{i:?}");
        }
        for i in ["", "-x", ".x", "a b", "x\n\n"] {
            assert!(!image(i), "{i:?}");
        }
        for u in ["a", "_a", "a-b_9", &"a".repeat(32), "bob\n"] {
            assert!(unix_user(u), "{u:?}");
        }
        for u in ["", "Bob", "9a", "-a", &"a".repeat(33), "a b"] {
            assert!(!unix_user(u), "{u:?}");
        }
    }
}
