//! The dependency-direction check (docs/RUST_ARCHITECTURE.md §5, DESIGN.md §29 boundary test 1).
//!
//! Every workspace member must be a crate of that document's table, every dependency between
//! orch crates must be an edge of its graph, and the five prohibition rules must hold. Rules
//! about a crate that does not exist yet (`orch-tui`, `orch-adapter-codex`) have nothing to
//! look at and so apply as soon as the crate is created.
//!
//! The rules read the members' manifests (`cargo metadata --no-deps`), so they only see what a
//! member declares. Two more checks keep the rest of the graph from hiding an edge: a path
//! dependency points only at a member (a path crate outside the workspace is never read, so
//! it could carry any edge), and the committed Cargo.lock, which lists the whole resolved graph,
//! holds no orch crate from git or a registry and no path package other than the members, each
//! of which it lists once. The lock is read strictly (see `parse_lock`), because `--locked`
//! compares what Cargo parses from it, not its text.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The crates of docs/RUST_ARCHITECTURE.md §2 and §3. A crate missing here fails the check:
/// a new crate changes that document first, then this list.
pub const KNOWN: &[&str] = &[
    "orch",
    "orch-adapter-agy",
    "orch-adapter-claude",
    "orch-adapter-codex",
    "orch-client",
    "orch-contract",
    "orch-engine",
    "orch-harness",
    "orch-mergeq",
    "orch-mergeq-model",
    "orch-mock",
    "orch-store",
    "orch-tui",
    "xtask",
];

/// The graph of §5: (from, to). Any dependency kind may use these edges.
const EDGES: &[(&str, &str)] = &[
    ("orch", "orch-tui"),
    ("orch", "orch-client"),
    // The executable reads the contract's types to wire `orch status` and `orch stop`.
    ("orch", "orch-contract"),
    ("orch", "orch-engine"),
    ("orch", "orch-adapter-claude"),
    ("orch", "orch-adapter-agy"),
    ("orch", "orch-adapter-codex"),
    ("orch-tui", "orch-client"),
    ("orch-tui", "orch-contract"),
    ("orch-client", "orch-contract"),
    ("orch-client", "orch-store"),
    ("orch-engine", "orch-contract"),
    ("orch-engine", "orch-store"),
    ("orch-engine", "orch-mergeq"),
    ("orch-engine", "orch-harness"),
    ("orch-adapter-claude", "orch-harness"),
    ("orch-adapter-agy", "orch-harness"),
    ("orch-adapter-codex", "orch-harness"),
    ("orch-mock", "orch-client"),
    ("orch-mock", "orch-contract"),
    ("orch-mergeq-model", "orch-mergeq"),
    // Rule 2: xtask is the one crate that turns on orch-contract's `schema` feature.
    ("xtask", "orch-contract"),
];

/// Edges of §5 allowed only as a dev-dependency: the TUI tests against the Mock (rule 1), and
/// the executable's coupling tests start the engine over a test database and replay the Mock's
/// scenarios.
const DEV_EDGES: &[(&str, &str)] = &[
    ("orch-tui", "orch-mock"),
    ("orch", "orch-mock"),
    ("orch", "orch-store"),
];

/// Rule 2: the external crates orch-contract may use.
const CONTRACT_EXTERNAL: &[&str] = &["serde", "serde_json"];
const SCHEMA_FEATURE: &str = "schema";
const SCHEMARS: &str = "schemars";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Dev,
    Build,
}

#[derive(Clone, Debug)]
pub struct Dep {
    /// The package name (not a rename).
    pub name: String,
    pub kind: Kind,
    pub optional: bool,
    /// Features of the dependency this crate turns on.
    pub features: Vec<String>,
    /// An orch crate or xtask (a workspace member, a crate of the §2/§3 table or any `orch-*`
    /// package), as opposed to an external crate, wherever it comes from.
    pub internal: bool,
    /// The directory a path dependency comes from; `None` for a registry or git dependency.
    pub path: Option<PathBuf>,
    /// The key the dependency has in this crate's manifest when renamed
    /// (`key = { package = "..." }`); feature entries name it as `<key>/<feature>`.
    pub rename: Option<String>,
}

impl Dep {
    /// The name this crate's feature table uses for the dependency.
    pub fn key(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug)]
pub struct Crate {
    pub name: String,
    pub version: String,
    /// The directory of the crate's manifest.
    pub dir: PathBuf,
    pub deps: Vec<Dep>,
    /// The crate's own `[features]` table.
    pub features: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Default)]
pub struct Workspace {
    /// The workspace root, where Cargo.lock lives.
    pub root: PathBuf,
    pub crates: Vec<Crate>,
}

impl Workspace {
    /// `p` relative to the workspace root when it lies inside it, for messages.
    fn show(&self, p: &Path) -> String {
        match p.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
            Ok(rel) => rel.display().to_string(),
            Err(_) => p.display().to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// A workspace member that is not in the §2/§3 table.
    UnknownCrate,
    /// A dependency between orch crates that is not an edge of the §5 graph.
    Graph,
    /// §5 prohibition rules 1 to 5.
    Prohibition(u8),
    /// An orch crate taken from a registry or git instead of this workspace, or from a path
    /// other than the member of that name: the graph and the rules only see the members, so
    /// such a dependency would slip past them.
    NotLocal,
    /// A path dependency, or a path package in Cargo.lock, that is not a workspace member: the
    /// check never reads its manifest, so it could carry any edge past the rules.
    NotMember,
    /// Cargo.lock does not list every member exactly once as a path package: it was not read
    /// the way Cargo reads it, so its other entries prove nothing either.
    LockMismatch,
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rule::UnknownCrate => write!(f, "unknown crate"),
            Rule::Graph => write!(f, "graph"),
            Rule::Prohibition(n) => write!(f, "rule {n}"),
            Rule::NotLocal => write!(f, "not local"),
            Rule::NotMember => write!(f, "not a member"),
            Rule::LockMismatch => write!(f, "lock mismatch"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Violation {
    pub rule: Rule,
    pub message: String,
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Normal => "dependency",
        Kind::Dev => "dev-dependency",
        Kind::Build => "build-dependency",
    }
}

/// Whether `name` is an orch crate's: a workspace member, a crate of the §2/§3 table or any
/// `orch-*` package.
fn orch_named(name: &str, members: &BTreeSet<&str>) -> bool {
    members.contains(name) || KNOWN.contains(&name) || name.starts_with("orch-")
}

/// Reads `cargo metadata --format-version 1` output into the workspace members and the
/// dependencies they declare.
pub fn parse_metadata(json: &[u8]) -> Result<Workspace, String> {
    let v: Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let root = PathBuf::from(v["workspace_root"].as_str().ok_or("no workspace_root")?);
    let members: BTreeSet<&str> = v["workspace_members"]
        .as_array()
        .ok_or("no workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let packages = v["packages"].as_array().ok_or("no packages")?;
    let mut raw = Vec::new();
    for p in packages {
        let id = p["id"].as_str().ok_or("package without id")?;
        if members.contains(id) {
            raw.push(p);
        }
    }
    let names: BTreeSet<&str> = raw.iter().filter_map(|p| p["name"].as_str()).collect();
    let mut crates = Vec::new();
    for p in raw {
        let name = p["name"]
            .as_str()
            .ok_or("package without name")?
            .to_string();
        let version = p["version"]
            .as_str()
            .ok_or_else(|| format!("{name}: no version"))?
            .to_string();
        let dir = p["manifest_path"]
            .as_str()
            .and_then(|m| Path::new(m).parent())
            .ok_or_else(|| format!("{name}: no manifest_path"))?
            .to_path_buf();
        let mut deps = Vec::new();
        for d in p["dependencies"]
            .as_array()
            .ok_or("package without dependencies")?
        {
            let dep_name = d["name"].as_str().ok_or("dependency without name")?;
            let kind = match d["kind"].as_str() {
                None => Kind::Normal,
                Some("dev") => Kind::Dev,
                Some("build") => Kind::Build,
                Some(other) => return Err(format!("{name}: unknown dependency kind {other:?}")),
            };
            deps.push(Dep {
                name: dep_name.to_string(),
                kind,
                optional: d["optional"].as_bool().unwrap_or(false),
                features: strings(&d["features"]),
                internal: orch_named(dep_name, &names),
                path: d["path"].as_str().map(PathBuf::from),
                rename: d["rename"].as_str().map(str::to_string),
            });
        }
        let features = p["features"]
            .as_object()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), strings(v))).collect())
            .unwrap_or_default();
        crates.push(Crate {
            name,
            version,
            dir,
            deps,
            features,
        });
    }
    Ok(Workspace { root, crates })
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Every violation of §5 in the workspace, in a stable order.
pub fn check(ws: &Workspace) -> Vec<Violation> {
    let mut out = Vec::new();
    // orch-contract's features that turn `schema` or schemars on, directly or through other
    // features.
    let schema_features: BTreeSet<String> = ws
        .crates
        .iter()
        .find(|c| c.name == "orch-contract")
        .map(|c| {
            c.features
                .keys()
                .filter(|f| {
                    let reached = closure(c, f);
                    reached.contains(SCHEMA_FEATURE) || pulls_schemars(c, &reached)
                })
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .chain([SCHEMA_FEATURE.to_string()])
        .collect();
    // Which member lives in which directory, and the other way round.
    let member_at: BTreeMap<&Path, &str> = ws
        .crates
        .iter()
        .map(|c| (c.dir.as_path(), c.name.as_str()))
        .collect();
    let dir_of: BTreeMap<&str, &Path> = ws
        .crates
        .iter()
        .map(|c| (c.name.as_str(), c.dir.as_path()))
        .collect();
    let mut bad = |rule: Rule, message: String| out.push(Violation { rule, message });

    for c in &ws.crates {
        let from = c.name.as_str();
        if !KNOWN.contains(&from) {
            bad(
                Rule::UnknownCrate,
                format!(
                    "{from} is not a crate of docs/RUST_ARCHITECTURE.md §2/§3; add it to that \
                     document (and to xtask's list) first"
                ),
            );
        }
        for d in &c.deps {
            let to = d.name.as_str();
            let what = kind_name(d.kind);
            // Where the dependency comes from. A path crate outside the members is never read,
            // so whatever it depends on would pass unseen; an orch crate comes only from the
            // member of that name.
            match d.path.as_deref() {
                Some(p) => match member_at.get(p) {
                    None => {
                        let member = dir_of
                            .get(to)
                            .map(|m| format!(" ({to} is {})", ws.show(m)))
                            .unwrap_or_default();
                        bad(
                            Rule::NotMember,
                            format!(
                                "{from} -> {to} ({what}) comes from {}, which is not a workspace \
                                 member{member}; a path dependency points only at a member",
                                ws.show(p)
                            ),
                        );
                    }
                    Some(m) if *m != to => bad(
                        Rule::NotLocal,
                        format!(
                            "{from} -> {to} ({what}) points at {}, the directory of {m}",
                            ws.show(p)
                        ),
                    ),
                    Some(_) => {}
                },
                None if d.internal => bad(
                    Rule::NotLocal,
                    format!(
                        "{from} -> {to} ({what}) does not come from this workspace by path; an \
                         orch crate is used only from here"
                    ),
                ),
                None => {}
            }
            if d.internal {
                let edge = EDGES.contains(&(from, to));
                let dev_edge = d.kind == Kind::Dev && DEV_EDGES.contains(&(from, to));
                if !edge && !dev_edge {
                    bad(
                        Rule::Graph,
                        format!("{from} -> {to} ({what}) is not an edge of the §5 graph"),
                    );
                }
            }

            // Rule 1: orch-tui depends only on orch-contract and orch-client (orch-mock as a
            // dev-dependency only).
            if from == "orch-tui" && d.internal {
                let ok = matches!(to, "orch-contract" | "orch-client")
                    || (to == "orch-mock" && d.kind == Kind::Dev);
                if !ok {
                    bad(
                        Rule::Prohibition(1),
                        format!(
                            "orch-tui -> {to} ({what}): the TUI uses only orch-contract and \
                             orch-client (orch-mock only as a dev-dependency)"
                        ),
                    );
                }
            }

            // Rule 2: orch-contract depends on no orch crate; externally only serde and
            // serde_json, plus schemars behind the `schema` feature.
            if from == "orch-contract" {
                if d.internal {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "orch-contract -> {to} ({what}): the contract depends on no orch crate"
                        ),
                    );
                } else if to == SCHEMARS {
                    if !d.optional || d.kind != Kind::Normal {
                        bad(
                            Rule::Prohibition(2),
                            format!(
                                "orch-contract -> schemars ({what}) must be an optional \
                                 dependency, turned on only by the `schema` feature"
                            ),
                        );
                    }
                } else if !CONTRACT_EXTERNAL.contains(&to) {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "orch-contract -> {to} ({what}): the contract's external crates are \
                             serde and serde_json only (schemars behind `schema`)"
                        ),
                    );
                }
            }

            // Rule 2: schemars is orch-contract's alone, under any kind or key. Every other
            // crate, xtask included, reaches it only through orch-contract's `schema` feature.
            if to == SCHEMARS && from != "orch-contract" {
                bad(
                    Rule::Prohibition(2),
                    format!(
                        "{from} -> schemars ({what}): only orch-contract depends on schemars; \
                         xtask uses it through orch-contract's `schema` feature"
                    ),
                );
            }

            // The `schema` feature of orch-contract is xtask's alone, also through another
            // contract feature that turns it on.
            if to == "orch-contract" && from != "xtask" {
                for f in d.features.iter().filter(|f| schema_features.contains(*f)) {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "{from} turns on orch-contract's `{f}` feature, which turns on \
                             `schema`; only xtask may"
                        ),
                    );
                }
            }

            // Rule 3: orch-mergeq uses the standard library only.
            if from == "orch-mergeq" {
                bad(
                    Rule::Prohibition(3),
                    format!(
                        "orch-mergeq -> {to} ({what}): the merge-queue state machine is std only"
                    ),
                );
            }

            // Rule 4: adapters never depend on the engine or the store.
            if from.starts_with("orch-adapter-") && matches!(to, "orch-engine" | "orch-store") {
                bad(
                    Rule::Prohibition(4),
                    format!(
                        "{from} -> {to} ({what}): an adapter depends on neither the engine nor the store"
                    ),
                );
            }

            // Rule 5: the engine never depends on the TUI.
            if from == "orch-engine" && to == "orch-tui" {
                bad(
                    Rule::Prohibition(5),
                    format!(
                        "orch-engine -> orch-tui ({what}): the engine does not depend on the TUI"
                    ),
                );
            }
        }

        // Features that reach orch-contract's `schema` from another crate, under the key the
        // dependency has there (a rename included).
        if from != "xtask" {
            let keys: BTreeSet<&str> = c
                .deps
                .iter()
                .filter(|d| d.name == "orch-contract")
                .map(Dep::key)
                .collect();
            for (feat, list) in &c.features {
                let turns_on_schema = list.iter().any(|x| {
                    let Some((key, f)) = x.split_once('/') else {
                        return false;
                    };
                    let key = key.strip_suffix('?').unwrap_or(key);
                    keys.contains(key) && schema_features.contains(f)
                });
                if turns_on_schema {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "{from}'s feature `{feat}` turns on orch-contract's `schema` \
                             feature; only xtask may"
                        ),
                    );
                }
            }
        }

        // Rule 2: schemars comes in only through `schema`. No other feature, `default`
        // included, turns on schemars or `schema`, directly or through other features.
        if from == "orch-contract" {
            for feat in c.features.keys().filter(|f| *f != SCHEMA_FEATURE) {
                let reached = closure(c, feat);
                if reached.contains(SCHEMA_FEATURE) || pulls_schemars(c, &reached) {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "orch-contract's feature `{feat}` turns on `schema` or schemars; \
                             only `schema` may, and only xtask turns it on"
                        ),
                    );
                }
            }
        }
    }
    out
}

/// Whether the feature entries `reached` of `c` turn schemars on, under the key schemars has
/// in `c`'s manifest (a rename included): `key`, `dep:key`, `key/f` or `key?/f`.
fn pulls_schemars(c: &Crate, reached: &BTreeSet<&str>) -> bool {
    let keys: BTreeSet<&str> = c
        .deps
        .iter()
        .filter(|d| d.name == SCHEMARS)
        .map(Dep::key)
        .chain([SCHEMARS])
        .collect();
    reached.iter().any(|x| {
        let x = x.strip_prefix("dep:").unwrap_or(x);
        let key = x.split_once('/').map_or(x, |(k, _)| k);
        keys.contains(key.strip_suffix('?').unwrap_or(key))
    })
}

/// Everything the feature `start` of `c` turns on, transitively: its own features and the
/// entries they list (`dep:x`, `x/f` included). `start` itself is in the set.
fn closure<'a>(c: &'a Crate, start: &'a str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![start];
    while let Some(f) = todo.pop() {
        if !seen.insert(f) {
            continue;
        }
        if let Some(list) = c.features.get(f) {
            todo.extend(list.iter().map(String::as_str));
        }
    }
    seen
}

/// A `[[package]]` entry of Cargo.lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockPackage {
    pub name: String,
    pub version: String,
    /// `registry+...`, `sparse+...` or `git+...`; `None` for a path package (a member, a path
    /// dependency or a `[patch]` to a path). Cargo writes no source for a path package and reads
    /// `path+file://...` as one, so parse_lock turns that source into `None` as well.
    pub source: Option<String>,
}

/// The tables Cargo writes in Cargo.lock (`[metadata]` only in the old formats 1 and 2).
const LOCK_TABLES: &[&str] = &["[[package]]", "[[patch.unused]]", "[metadata]"];
/// The keys Cargo writes in a `[[package]]` or `[[patch.unused]]` entry.
const LOCK_KEYS: &[&str] = &[
    "name",
    "version",
    "source",
    "checksum",
    "dependencies",
    "replace",
];
/// The source kinds Cargo reads in Cargo.lock other than `path+`.
const LOCK_SOURCES: &[&str] = &["registry+", "sparse+", "git+"];

/// The text of a TOML basic string with no escape and no quote inside, the only kind of string
/// Cargo writes in Cargo.lock.
fn lock_string(s: &str) -> Option<&str> {
    s.strip_prefix('"')?
        .strip_suffix('"')
        .filter(|v| !v.contains(['"', '\\']))
}

/// Reads the `name`, `version` and `source` of every `[[package]]` entry of a Cargo.lock.
///
/// `--locked` does not hold the file to the text Cargo writes: Cargo parses the committed lock
/// and the one it would write and compares the two graphs. So every layout that TOML reads the
/// same way passes `--locked` (`[[ package ]]`, a comment after a header, an indented header, an
/// inline `package = [...]`), and a reader that picked out some lines and skipped the rest would
/// see a different graph from Cargo's. This reader accepts only the layout Cargo writes, each
/// line of which it reads the way TOML does, and refuses every other line:
///
/// - before the first table: blank lines, comments and `version = <number>` once;
/// - the tables `[[package]]`, `[[patch.unused]]` (patches the graph does not use) and
///   `[metadata]`, each header alone on its line and not indented;
/// - in an entry: each key of `LOCK_KEYS` at most once, as `key = "text"`, except
///   `dependencies = [` followed by ` "text",` lines and a `]` line;
/// - in `[metadata]`: `"text" = "text"` lines;
/// - blank lines and comments between those lines, outside an array.
///
/// An entry needs a name and a version, and a source of a kind Cargo reads.
pub fn parse_lock(text: &str) -> Result<Vec<LockPackage>, String> {
    /// A `[[package]]` entry (`graph`) or a `[[patch.unused]]` one.
    struct Entry {
        line: usize,
        graph: bool,
        keys: BTreeMap<String, String>,
    }
    enum Table {
        Top,
        Entry(Entry),
        Metadata,
    }
    fn finish(e: Entry, out: &mut Vec<LockPackage>) -> Result<(), String> {
        let (Some(name), Some(version)) = (e.keys.get("name"), e.keys.get("version")) else {
            return Err(format!(
                "the entry at line {} has no name or no version",
                e.line
            ));
        };
        let source = match e.keys.get("source") {
            None => None,
            Some(s) if s.starts_with("path+") => None,
            Some(s) if LOCK_SOURCES.iter().any(|k| s.starts_with(k)) => Some(s.clone()),
            Some(s) => {
                return Err(format!(
                    "the entry at line {} has a source Cargo does not read: {s}",
                    e.line
                ));
            }
        };
        if e.graph {
            out.push(LockPackage {
                name: name.clone(),
                version: version.clone(),
                source,
            });
        }
        Ok(())
    }
    let mut out = Vec::new();
    let mut table = Table::Top;
    let mut top_version = false;
    let mut in_array = false;
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim_end();
        let unknown = || {
            format!(
                "line {}: Cargo does not write `{line}` in Cargo.lock, and this check reads only \
                 the lines Cargo writes",
                i + 1
            )
        };
        if in_array {
            let item = || {
                line.strip_prefix(' ')
                    .and_then(|l| l.strip_suffix(','))
                    .and_then(lock_string)
            };
            if line == "]" {
                in_array = false;
            } else if item().is_none() {
                return Err(unknown());
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if !LOCK_TABLES.contains(&line) {
                return Err(unknown());
            }
            let next = match line {
                "[metadata]" => Table::Metadata,
                _ => Table::Entry(Entry {
                    line: i + 1,
                    graph: line == "[[package]]",
                    keys: BTreeMap::new(),
                }),
            };
            if let Table::Entry(e) = std::mem::replace(&mut table, next) {
                finish(e, &mut out)?;
            }
            continue;
        }
        // Not indented, one space around `=`: a key that TOML reads as exactly this key.
        let Some((key, value)) = line.split_once(" = ") else {
            return Err(unknown());
        };
        match &mut table {
            Table::Top => {
                let number = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
                if key != "version" || !number || top_version {
                    return Err(unknown());
                }
                top_version = true;
            }
            Table::Metadata => {
                if lock_string(key).is_none() || lock_string(value).is_none() {
                    return Err(unknown());
                }
            }
            Table::Entry(e) => {
                if !LOCK_KEYS.contains(&key) || e.keys.contains_key(key) {
                    return Err(unknown());
                }
                let text = if key == "dependencies" {
                    if value != "[" {
                        return Err(unknown());
                    }
                    in_array = true;
                    String::new()
                } else {
                    lock_string(value).ok_or_else(unknown)?.to_string()
                };
                e.keys.insert(key.to_string(), text);
            }
        }
    }
    if in_array {
        return Err("Cargo.lock ends inside an array".into());
    }
    if let Table::Entry(e) = table {
        finish(e, &mut out)?;
    }
    Ok(out)
}

/// Every violation of §5 in Cargo.lock, which lists the whole resolved graph for every
/// platform with no network: also what the members' dependencies pull in and what `[patch]`
/// or `[replace]` swaps in, none of which the members' manifests show.
pub fn check_lock(ws: &Workspace, lock: &[LockPackage]) -> Vec<Violation> {
    let names: BTreeSet<&str> = ws.crates.iter().map(|c| c.name.as_str()).collect();
    let mut out = Vec::new();
    for p in lock {
        let (name, version) = (p.name.as_str(), p.version.as_str());
        let member = ws
            .crates
            .iter()
            .any(|c| c.name == name && c.version == version);
        match &p.source {
            Some(source) if orch_named(name, &names) => out.push(Violation {
                rule: Rule::NotLocal,
                message: format!(
                    "Cargo.lock has {name} {version} from {source}; an orch crate comes only \
                     from this workspace, also as a dependency of a dependency"
                ),
            }),
            None if !member => out.push(Violation {
                rule: Rule::NotMember,
                message: format!(
                    "Cargo.lock has {name} {version} from a local path that is not a workspace \
                     member (a path dependency or a `[patch]`); only members come by path"
                ),
            }),
            _ => {}
        }
    }
    // Cargo lists every member exactly once, as a path package. Anything else means the file
    // was not read the way Cargo reads it, and then the checks above saw another graph.
    for c in &ws.crates {
        let n = lock
            .iter()
            .filter(|p| p.source.is_none() && p.name == c.name && p.version == c.version)
            .count();
        if n != 1 {
            out.push(Violation {
                rule: Rule::LockMismatch,
                message: format!(
                    "Cargo.lock lists the member {} {} {n} times as a path package; Cargo \
                     lists every member once, so the file was not read as Cargo reads it",
                    c.name, c.version
                ),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where a crate lives in the test workspace /w.
    fn dir(name: &str) -> PathBuf {
        if name == "xtask" {
            "/w/xtask".into()
        } else {
            format!("/w/crates/{name}").into()
        }
    }

    /// A dependency as cargo reports it: an orch crate by path from its member directory, an
    /// external crate from the registry.
    fn dep(name: &str, kind: Kind) -> Dep {
        let internal = name == "xtask" || name.starts_with("orch");
        Dep {
            name: name.into(),
            kind,
            optional: false,
            features: vec![],
            internal,
            path: internal.then(|| dir(name)),
            rename: None,
        }
    }

    fn krate(name: &str, deps: Vec<Dep>) -> Crate {
        Crate {
            name: name.into(),
            version: "0.0.1".into(),
            dir: dir(name),
            deps,
            features: BTreeMap::new(),
        }
    }

    fn find<'a>(ws: &'a mut Workspace, name: &str) -> &'a mut Crate {
        ws.crates.iter_mut().find(|c| c.name == name).unwrap()
    }

    /// Every crate of §2 with every edge of §5, the contract's allowed externals and the
    /// `schema` feature as §5 rule 2 describes it.
    fn full_design() -> Workspace {
        let mut crates: Vec<Crate> = KNOWN.iter().map(|n| krate(n, vec![])).collect();
        let mut ws = Workspace {
            root: "/w".into(),
            crates: Vec::new(),
        };
        for (from, to) in EDGES {
            let c = crates.iter_mut().find(|c| c.name == *from).unwrap();
            let mut d = dep(to, Kind::Normal);
            if (*from, *to) == ("xtask", "orch-contract") {
                d.features = vec![SCHEMA_FEATURE.into()];
            }
            c.deps.push(d);
        }
        for (from, to) in DEV_EDGES {
            let c = crates.iter_mut().find(|c| c.name == *from).unwrap();
            c.deps.push(dep(to, Kind::Dev));
        }
        let contract = crates
            .iter_mut()
            .find(|c| c.name == "orch-contract")
            .unwrap();
        contract.deps.push(dep("serde", Kind::Normal));
        contract.deps.push(dep("serde_json", Kind::Normal));
        contract.deps.push(dep("serde_json", Kind::Dev));
        contract.deps.push(Dep {
            optional: true,
            ..dep(SCHEMARS, Kind::Normal)
        });
        contract
            .features
            .insert(SCHEMA_FEATURE.into(), vec!["dep:schemars".into()]);
        contract.features.insert("default".into(), vec![]);
        let x = crates.iter_mut().find(|c| c.name == "xtask").unwrap();
        x.deps.push(dep("serde_json", Kind::Normal));
        ws.crates = crates;
        ws
    }

    fn rules(ws: &Workspace) -> Vec<Rule> {
        check(ws).into_iter().map(|v| v.rule).collect()
    }

    /// The check fails on `ws` and names `rule` among its reasons.
    #[track_caller]
    fn caught(ws: &Workspace, rule: Rule) {
        let found = rules(ws);
        assert!(
            found.contains(&rule),
            "expected {rule}, got {:?}",
            check(ws)
        );
    }

    #[test]
    fn the_whole_design_passes() {
        let v = check(&full_design());
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn crates_that_do_not_exist_yet_skip_their_rules() {
        let mut ws = full_design();
        ws.crates
            .retain(|c| c.name != "orch-tui" && c.name != "orch-adapter-codex");
        for c in &mut ws.crates {
            c.deps
                .retain(|d| d.name != "orch-tui" && d.name != "orch-adapter-codex");
        }
        assert!(check(&ws).is_empty());
    }

    #[test]
    fn an_unknown_orch_crate_fails() {
        let mut ws = full_design();
        ws.crates.push(krate("orch-commander", vec![]));
        caught(&ws, Rule::UnknownCrate);
    }

    #[test]
    fn an_edge_outside_the_graph_fails() {
        let mut ws = full_design();
        find(&mut ws, "orch-store")
            .deps
            .push(dep("orch-contract", Kind::Normal));
        assert_eq!(rules(&ws), vec![Rule::Graph]);
        // A dev-dependency is an edge too.
        let mut ws = full_design();
        find(&mut ws, "orch-engine")
            .deps
            .push(dep("orch-mock", Kind::Dev));
        assert_eq!(rules(&ws), vec![Rule::Graph]);
    }

    #[test]
    fn the_executable_uses_the_contract_and_tests_with_the_mock_and_the_store() {
        let mut ws = full_design();
        let orch = find(&mut ws, "orch");
        orch.deps.retain(|d| {
            !matches!(
                d.name.as_str(),
                "orch-contract" | "orch-mock" | "orch-store"
            )
        });
        orch.deps.push(dep("orch-contract", Kind::Normal));
        orch.deps.push(dep("orch-mock", Kind::Dev));
        orch.deps.push(dep("orch-store", Kind::Dev));
        let v = check(&ws);
        assert!(v.is_empty(), "{v:?}");
        // Only as dev-dependencies: the executable itself never runs the Mock or opens the
        // database past the engine and the client.
        for (to, kind) in [
            ("orch-mock", Kind::Normal),
            ("orch-mock", Kind::Build),
            ("orch-store", Kind::Normal),
            ("orch-store", Kind::Build),
        ] {
            let mut ws = full_design();
            find(&mut ws, "orch").deps.push(dep(to, kind));
            assert_eq!(rules(&ws), vec![Rule::Graph], "orch -> {to} ({kind:?})");
        }
        // The other crates gain nothing: the engine still may not test against the Mock.
        let mut ws = full_design();
        find(&mut ws, "orch-engine")
            .deps
            .push(dep("orch-mock", Kind::Dev));
        assert_eq!(rules(&ws), vec![Rule::Graph]);
        let mut ws = full_design();
        find(&mut ws, "orch")
            .deps
            .push(dep("orch-mergeq", Kind::Dev));
        assert_eq!(rules(&ws), vec![Rule::Graph]);
    }

    #[test]
    fn rule_1_tui_uses_only_contract_and_client() {
        for (to, kind) in [
            ("orch-engine", Kind::Normal),
            ("orch-store", Kind::Normal),
            ("orch-adapter-claude", Kind::Dev),
            ("orch-mock", Kind::Normal),
            ("orch-mock", Kind::Build),
        ] {
            let mut ws = full_design();
            find(&mut ws, "orch-tui").deps.push(dep(to, kind));
            caught(&ws, Rule::Prohibition(1));
        }
    }

    #[test]
    fn rule_2_contract_depends_on_no_orch_crate_and_only_on_serde() {
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .deps
            .push(dep("orch-store", Kind::Normal));
        caught(&ws, Rule::Prohibition(2));

        for external in ["tokio", "rusqlite"] {
            let mut ws = full_design();
            find(&mut ws, "orch-contract")
                .deps
                .push(dep(external, Kind::Normal));
            assert_eq!(rules(&ws), vec![Rule::Prohibition(2)], "{external}");
        }
    }

    #[test]
    fn rule_2_schemars_only_behind_the_schema_feature_and_only_for_xtask() {
        // schemars as a plain dependency.
        let mut ws = full_design();
        let c = find(&mut ws, "orch-contract");
        c.deps.retain(|d| d.name != SCHEMARS);
        c.deps.push(dep(SCHEMARS, Kind::Normal));
        caught(&ws, Rule::Prohibition(2));

        // `schema` on by default.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("default".into(), vec![SCHEMA_FEATURE.into()]);
        caught(&ws, Rule::Prohibition(2));

        // Another feature turns schemars on.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("docs".into(), vec!["dep:schemars".into()]);
        caught(&ws, Rule::Prohibition(2));

        // A crate other than xtask turns `schema` on, in its dependency or in a feature.
        let mut ws = full_design();
        let e = find(&mut ws, "orch-engine");
        e.deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push(SCHEMA_FEATURE.into());
        caught(&ws, Rule::Prohibition(2));
        let mut ws = full_design();
        find(&mut ws, "orch-mock")
            .features
            .insert("schemas".into(), vec!["orch-contract/schema".into()]);
        caught(&ws, Rule::Prohibition(2));
    }

    #[test]
    fn rule_2_renamed_schemars_inside_the_contract() {
        // orch-contract declares schemars under another key: `schema` may still turn it on.
        let renamed = || {
            let mut ws = full_design();
            let c = find(&mut ws, "orch-contract");
            c.deps
                .iter_mut()
                .find(|d| d.name == SCHEMARS)
                .unwrap()
                .rename = Some("s".into());
            c.features
                .insert(SCHEMA_FEATURE.into(), vec!["dep:s".into()]);
            ws
        };
        assert!(check(&renamed()).is_empty(), "{:?}", check(&renamed()));

        // Any other feature that reaches it under the new key is caught: `dep:s`, `s/...`,
        // `s?/...`, and the implicit feature `s`.
        for (feat, entry) in [
            ("default", "dep:s"),
            ("other", "s/derive"),
            ("other", "s?/derive"),
            ("s", "dep:s"),
        ] {
            let mut ws = renamed();
            find(&mut ws, "orch-contract")
                .features
                .insert(feat.into(), vec![entry.into()]);
            caught(&ws, Rule::Prohibition(2));
        }

        // A crate other than xtask that turns on such a feature is caught too.
        let mut ws = renamed();
        find(&mut ws, "orch-contract")
            .features
            .insert("other".into(), vec!["s/derive".into()]);
        find(&mut ws, "orch-engine")
            .deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push("other".into());
        let found = check(&ws);
        assert!(
            found
                .iter()
                .any(|v| v.rule == Rule::Prohibition(2) && v.message.starts_with("orch-engine")),
            "{found:?}"
        );
    }

    #[test]
    fn rule_2_schema_through_another_contract_feature_or_a_renamed_dependency() {
        // A contract feature that turns on `schema` is itself caught, and so is a crate other
        // than xtask that turns that feature on.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("extra".into(), vec![SCHEMA_FEATURE.into()]);
        caught(&ws, Rule::Prohibition(2));
        find(&mut ws, "orch-engine")
            .deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push("extra".into());
        let engine = check(&ws)
            .into_iter()
            .filter(|v| v.rule == Rule::Prohibition(2) && v.message.starts_with("orch-engine"))
            .count();
        assert_eq!(engine, 1, "{:?}", check(&ws));

        // Two steps away: `outer` turns on `extra`, which turns on `schema`.
        let mut ws = full_design();
        let c = find(&mut ws, "orch-contract");
        c.features
            .insert("extra".into(), vec![SCHEMA_FEATURE.into()]);
        c.features.insert("outer".into(), vec!["extra".into()]);
        let found = check(&ws);
        assert!(
            found.iter().any(|v| v.message.contains("`outer`")),
            "{found:?}"
        );

        // orch-contract renamed in orch-engine's manifest, `schema` turned on under the new key.
        let mut ws = full_design();
        let e = find(&mut ws, "orch-engine");
        e.deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .rename = Some("c".into());
        e.features.insert("sneaky".into(), vec!["c?/schema".into()]);
        caught(&ws, Rule::Prohibition(2));

        // A contract feature that reaches neither `schema` nor schemars is allowed anywhere.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("plain".into(), vec![]);
        let e = find(&mut ws, "orch-engine");
        e.deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push("plain".into());
        e.features
            .insert("p".into(), vec!["orch-contract/plain".into()]);
        assert!(check(&ws).is_empty(), "{:?}", check(&ws));
    }

    #[test]
    fn rule_3_mergeq_is_std_only() {
        for (to, kind) in [
            ("serde_json", Kind::Normal),
            ("proptest", Kind::Dev),
            ("cc", Kind::Build),
            ("orch-contract", Kind::Normal),
        ] {
            let mut ws = full_design();
            find(&mut ws, "orch-mergeq").deps.push(dep(to, kind));
            caught(&ws, Rule::Prohibition(3));
        }
    }

    #[test]
    fn rule_4_adapters_use_neither_engine_nor_store() {
        for (from, to, kind) in [
            ("orch-adapter-codex", "orch-engine", Kind::Normal),
            ("orch-adapter-claude", "orch-store", Kind::Dev),
            ("orch-adapter-agy", "orch-engine", Kind::Normal),
        ] {
            let mut ws = full_design();
            find(&mut ws, from).deps.push(dep(to, kind));
            caught(&ws, Rule::Prohibition(4));
        }
    }

    #[test]
    fn rule_5_engine_does_not_use_the_tui() {
        let mut ws = full_design();
        find(&mut ws, "orch-engine")
            .deps
            .push(dep("orch-tui", Kind::Dev));
        caught(&ws, Rule::Prohibition(5));
    }

    #[test]
    fn reads_cargo_metadata() {
        let json = br#"{
          "workspace_root": "/w",
          "workspace_members": ["path+file:///w/crates/orch-mergeq#0.0.1",
                                "path+file:///w/crates/orch-engine#0.0.1"],
          "packages": [
            {"id": "path+file:///w/crates/orch-mergeq#0.0.1", "name": "orch-mergeq",
             "version": "0.0.1", "manifest_path": "/w/crates/orch-mergeq/Cargo.toml",
             "dependencies": [], "features": {}},
            {"id": "path+file:///w/crates/orch-engine#0.0.1", "name": "orch-engine",
             "version": "0.0.2", "manifest_path": "/w/crates/orch-engine/Cargo.toml",
             "dependencies": [
               {"name": "orch-mergeq", "kind": null, "optional": false, "features": [],
                "path": "/w/crates/orch-mergeq"},
               {"name": "orch-mergeq", "kind": "dev", "optional": false, "features": [],
                "path": "/w/crates/orch-mergeq", "rename": "mq"},
               {"name": "serde_json", "kind": "build", "optional": true, "features": ["std"],
                "source": "registry+https://github.com/rust-lang/crates.io-index"},
               {"name": "orch-store", "kind": null, "optional": false, "features": [],
                "source": "git+https://example.invalid/orch?rev=0#0"}],
             "features": {"default": ["x"], "x": []}}
          ]
        }"#;
        let ws = parse_metadata(json).unwrap();
        assert_eq!(ws.root, Path::new("/w"));
        assert_eq!(ws.crates.len(), 2);
        let e = &ws.crates[1];
        assert_eq!(e.name, "orch-engine");
        assert_eq!(
            (e.version.as_str(), e.dir.as_path()),
            ("0.0.2", Path::new("/w/crates/orch-engine"))
        );
        assert_eq!(e.deps.len(), 4);
        assert!(e.deps[0].internal && e.deps[0].kind == Kind::Normal);
        assert_eq!(
            e.deps[0].path.as_deref(),
            Some(Path::new("/w/crates/orch-mergeq"))
        );
        assert!(e.deps[1].internal && e.deps[1].kind == Kind::Dev);
        assert_eq!((e.deps[0].key(), e.deps[1].key()), ("orch-mergeq", "mq"));
        let s = &e.deps[2];
        assert!(!s.internal && s.kind == Kind::Build && s.optional && s.features == ["std"]);
        // An orch crate from git is still an orch crate (not a workspace member here, but named
        // like one), and it is not local.
        let g = &e.deps[3];
        assert!(g.internal && g.path.is_none());
        assert_eq!(e.features["default"], ["x"]);
        assert_eq!(rules(&ws), vec![Rule::NotLocal]);
    }

    #[test]
    fn an_orch_crate_from_git_or_a_registry_fails() {
        // Before, a non-path orch dependency counted as external and skipped the graph and
        // rule 1: orch-tui could take orch-engine from git.
        let mut ws = full_design();
        let mut d = dep("orch-engine", Kind::Normal);
        d.path = None;
        find(&mut ws, "orch-tui").deps.push(d);
        let found = rules(&ws);
        for r in [Rule::NotLocal, Rule::Graph, Rule::Prohibition(1)] {
            assert!(found.contains(&r), "{r}: {:?}", check(&ws));
        }
        // An allowed edge taken from git fails on its source alone.
        let mut ws = full_design();
        let c = find(&mut ws, "orch-tui");
        let i = c.deps.iter().position(|d| d.name == "orch-client").unwrap();
        c.deps[i].path = None;
        assert_eq!(rules(&ws), vec![Rule::NotLocal]);
    }

    /// `cargo metadata --no-deps` of three members in /w, where orch-client also declares the
    /// dependency `extra` (a JSON object).
    fn metadata_with(extra: &str) -> Vec<u8> {
        format!(
            r#"{{
          "workspace_root": "/w",
          "workspace_members": ["path+file:///w/crates/orch-contract#0.0.1",
                                "path+file:///w/crates/orch-store#0.0.1",
                                "path+file:///w/crates/orch-client#0.0.1"],
          "packages": [
            {{"id": "path+file:///w/crates/orch-contract#0.0.1", "name": "orch-contract",
             "version": "0.0.1", "manifest_path": "/w/crates/orch-contract/Cargo.toml",
             "dependencies": [], "features": {{}}}},
            {{"id": "path+file:///w/crates/orch-store#0.0.1", "name": "orch-store",
             "version": "0.0.1", "manifest_path": "/w/crates/orch-store/Cargo.toml",
             "dependencies": [], "features": {{}}}},
            {{"id": "path+file:///w/crates/orch-client#0.0.1", "name": "orch-client",
             "version": "0.0.1", "manifest_path": "/w/crates/orch-client/Cargo.toml",
             "dependencies": [
               {{"name": "orch-contract", "kind": null, "optional": false, "features": [],
                "path": "/w/crates/orch-contract"}},
               {extra}],
             "features": {{}}}}
          ]
        }}"#
        )
        .into_bytes()
    }

    #[test]
    fn a_path_dependency_outside_the_members_fails() {
        // `exclude = ["third_party"]` in the root manifest keeps third_party/helper out of the
        // workspace, so --no-deps never lists what helper depends on: orch-client could reach
        // orch-engine through it.
        let ws = parse_metadata(&metadata_with(
            r#"{"name": "helper", "kind": null, "optional": false, "features": [],
                "path": "/w/third_party/helper"}"#,
        ))
        .unwrap();
        let found = check(&ws);
        assert_eq!(rules(&ws), vec![Rule::NotMember], "{found:?}");
        assert!(found[0].message.contains("third_party/helper"), "{found:?}");

        // Any kind, from any crate, and a path outside the repository too.
        for (kind, path) in [
            (Kind::Normal, "/w/third_party/helper"),
            (Kind::Dev, "/w/third_party/helper"),
            (Kind::Build, "/elsewhere/helper"),
        ] {
            let mut ws = full_design();
            let mut d = dep("helper", kind);
            d.path = Some(path.into());
            find(&mut ws, "orch-tui").deps.push(d);
            assert_eq!(rules(&ws), vec![Rule::NotMember], "{kind:?} {path}");
        }
    }

    #[test]
    fn an_orch_crate_from_another_path_fails() {
        // A copy of orch-store under another version at third_party/orch-store, excluded from
        // the workspace: same name, another crate, and its dependencies are never read.
        let ws = parse_metadata(&metadata_with(
            r#"{"name": "orch-store", "kind": null, "optional": false, "features": [],
                "path": "/w/third_party/orch-store"}"#,
        ))
        .unwrap();
        let found = check(&ws);
        assert_eq!(rules(&ws), vec![Rule::NotMember], "{found:?}");
        assert!(
            found[0].message.contains("third_party/orch-store")
                && found[0]
                    .message
                    .contains("(orch-store is crates/orch-store)"),
            "{found:?}"
        );

        // A path that is the directory of another member.
        let mut ws = full_design();
        find(&mut ws, "orch-client")
            .deps
            .iter_mut()
            .find(|d| d.name == "orch-store")
            .unwrap()
            .path = Some(dir("orch-contract"));
        assert_eq!(rules(&ws), vec![Rule::NotLocal], "{:?}", check(&ws));
    }

    #[test]
    fn rule_2_schemars_only_in_the_contract() {
        // xtask too: it reaches schemars through orch-contract's `schema` feature.
        for (from, kind, rename) in [
            ("orch-mock", Kind::Normal, None),
            ("orch-mock", Kind::Dev, None),
            ("orch-mock", Kind::Build, None),
            ("orch-mock", Kind::Normal, Some("js")),
            ("orch-engine", Kind::Normal, None),
            ("xtask", Kind::Normal, None),
            ("xtask", Kind::Dev, None),
        ] {
            let mut ws = full_design();
            let mut d = dep(SCHEMARS, kind);
            d.rename = rename.map(str::to_string);
            find(&mut ws, from).deps.push(d);
            assert_eq!(
                rules(&ws),
                vec![Rule::Prohibition(2)],
                "{from} -> schemars ({kind:?}, key {rename:?})"
            );
        }
    }

    /// The Cargo.lock of `full_design()`'s members and serde from the registry, then `extra`.
    fn lock_with(extra: &str) -> String {
        let mut s = String::from(
            "# This file is automatically @generated by Cargo.\n\
             # It is not intended for manual editing.\n\
             version = 4\n",
        );
        for name in KNOWN {
            s += &format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"0.0.1\"\n\
                 dependencies = [\n \"serde\",\n]\n"
            );
        }
        s += "\n[[package]]\nname = \"serde\"\nversion = \"1.0.228\"\n\
              source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
              checksum = \"0000\"\n";
        s + extra
    }

    fn lock_rules(lock: &str) -> Vec<Rule> {
        let lock = parse_lock(lock).unwrap();
        check_lock(&full_design(), &lock)
            .into_iter()
            .map(|v| v.rule)
            .collect()
    }

    #[test]
    fn reads_the_lock() {
        let lock = parse_lock(&lock_with("")).unwrap();
        assert_eq!(lock.len(), KNOWN.len() + 1);
        assert_eq!(
            lock[0],
            LockPackage {
                name: "orch".into(),
                version: "0.0.1".into(),
                source: None,
            }
        );
        assert_eq!(
            lock.last().unwrap().source.as_deref(),
            Some("registry+https://github.com/rust-lang/crates.io-index")
        );
        assert!(check_lock(&full_design(), &lock).is_empty());

        // Other tables are not packages: an unused patch, the old [metadata] table.
        let other = "\n[[patch.unused]]\nname = \"helper\"\nversion = \"0.1.0\"\n\
                     \n[metadata]\n\"checksum x 0.1.0\" = \"0000\"\n";
        assert_eq!(
            parse_lock(&lock_with(other)).unwrap().len(),
            KNOWN.len() + 1
        );

        // An entry it cannot read stops the check instead of passing it.
        for bad in [
            "[[package]]\nversion = \"1.0.0\"\n",
            "[[package]]\nname = \"x\"\n\n[[package]]\nname = \"y\"\nversion = \"1.0.0\"\n",
            "[[package]]\nname = 'x'\nversion = \"1.0.0\"\n",
            "[[package]]\nname = \"x\"\nversion = \"1.0.0\"\nsource = \"a\\\"b\"\n",
        ] {
            assert!(parse_lock(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_lock_has_no_orch_crate_from_git_or_a_registry() {
        // An external crate that itself depends on an orch crate from git: --no-deps shows
        // neither, the lock lists both.
        for (name, source) in [
            ("orch-engine", "git+https://example.invalid/orch?rev=0#0"),
            (
                "orch-commander",
                "registry+https://github.com/rust-lang/crates.io-index",
            ),
            (
                "xtask",
                "registry+https://github.com/rust-lang/crates.io-index",
            ),
            ("orch-commander", "sparse+https://index.example.invalid/"),
        ] {
            let extra = format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"0.0.1\"\nsource = \"{source}\"\n"
            );
            assert_eq!(
                lock_rules(&lock_with(&extra)),
                vec![Rule::NotLocal],
                "{name}"
            );
        }
    }

    #[test]
    fn the_lock_has_no_path_package_outside_the_members() {
        // A path crate that is not a member (a `[patch]` to a path, or a path dependency of
        // such a crate), and a copy of a member under another version.
        for (name, version) in [
            ("helper", "0.1.0"),
            ("serde", "1.0.228"),
            ("orch-store", "0.0.2"),
        ] {
            let extra = format!("\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n");
            assert_eq!(
                lock_rules(&lock_with(&extra)),
                vec![Rule::NotMember],
                "{name} {version}"
            );
        }
    }

    #[test]
    fn a_path_source_in_the_lock_is_a_path_package() {
        // Cargo never writes a source for a path package, but reads `path+file://...` as one
        // and so accepts it under --locked.
        for (name, version) in [("helper", "0.1.0"), ("orch-store", "0.0.2")] {
            let extra = format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n\
                 source = \"path+file:///w/third_party/{name}\"\n"
            );
            assert_eq!(
                lock_rules(&lock_with(&extra)),
                vec![Rule::NotMember],
                "{name} {version}"
            );
        }
        // A member's own entry written with its path is still that member.
        let own = "name = \"orch-store\"\nversion = \"0.0.1\"\n";
        let lock = lock_with("").replace(
            own,
            &format!("{own}source = \"path+file:///w/crates/orch-store\"\n"),
        );
        assert!(lock.contains("path+file"));
        assert!(lock_rules(&lock).is_empty());
    }

    #[test]
    fn a_lock_in_another_layout_stops_the_check() {
        // --locked compares the graphs Cargo parses, not the text, and TOML reads each of these
        // like the lock Cargo writes. A reader that skipped or merged such lines would not see
        // the helper entry, or would give it the source of the entry before it.
        let helper = "name = \"helper\"\nversion = \"0.1.0\"\n";
        for header in [
            "[[ package ]]",
            "[[package]] # x",
            "  [[package]]",
            "\t[[package]]",
            "[[package]]# x",
            "[[\"package\"]]",
        ] {
            assert!(
                parse_lock(&lock_with(&format!("\n{header}\n{helper}"))).is_err(),
                "{header}"
            );
        }
        // The whole lock as one inline array of tables.
        let mut inline = String::from("version = 4\npackage = [\n");
        for name in KNOWN {
            inline += &format!("  {{ name = \"{name}\", version = \"0.0.1\" }},\n");
        }
        inline += "  { name = \"helper\", version = \"0.1.0\" },\n]\n";
        assert!(parse_lock(&inline).is_err());

        // Other lines Cargo does not write, in an entry, in an array or before the first table.
        for bad in [
            "\n[[package]]\nname = \"helper\" # x\nversion = \"0.1.0\"\n",
            "\n[[package]]\n\"name\" = \"helper\"\nversion = \"0.1.0\"\n",
            "\n[[package]]\n  name = \"helper\"\nversion = \"0.1.0\"\n",
            "\n[[package]]\nname=\"helper\"\nversion = \"0.1.0\"\n",
            "\n[[package]]\nname.x = \"helper\"\nversion = \"0.1.0\"\n",
            "\n[[package]]\nname = \"helper\"\nname = \"x\"\nversion = \"0.1.0\"\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\npath = \"x\"\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\ndependencies = [\"serde\"]\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\ndependencies = [\n \"serde\"\n]\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\ndependencies = [\n  \"serde\",\n]\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\ndependencies = [\n\n]\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\ndependencies = [\n \"serde\",\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\ndependencies = [\n \"serde\",\n\
             [[package]]\nname = \"x\"\nversion = \"0.1.0\"\n]\n",
            "\n[[package]]\nname = \"helper\"\nversion = \"0.1.0\"\n\
             source = \"directory+file:///w/vendor\"\n",
            "\n[package]\nname = \"helper\"\nversion = \"0.1.0\"\n",
            "\n[metadata]\nname = \"helper\"\n",
        ] {
            assert!(parse_lock(&lock_with(bad)).is_err(), "{bad}");
        }
        for top in [
            "version = 4\nversion = 4\n",
            "version = \"4\"\n",
            "version = 4 # x\n",
            "package = []\n",
            "name = \"helper\"\nversion = \"0.1.0\"\n",
        ] {
            assert!(parse_lock(top).is_err(), "{top}");
        }
    }

    #[test]
    fn the_lock_lists_every_member_once() {
        let entry = "\n[[package]]\nname = \"orch-store\"\nversion = \"0.0.1\"\n\
                     dependencies = [\n \"serde\",\n]\n";
        let full = lock_with("");
        assert!(full.contains(entry));
        // Missing, or listed twice (one of them with its path as the source).
        let twice = "\n[[package]]\nname = \"orch-store\"\nversion = \"0.0.1\"\n\
                     source = \"path+file:///w/crates/orch-store\"\n";
        for lock in [full.replace(entry, ""), lock_with(twice)] {
            assert_eq!(lock_rules(&lock), vec![Rule::LockMismatch], "{lock}");
        }
        // A lock with no packages at all misses every member.
        assert_eq!(lock_rules("version = 4\n").len(), KNOWN.len());
        // A member from a registry instead: not local, and no path package of that member.
        let registry = full.replace(
            "name = \"orch-store\"\nversion = \"0.0.1\"\n",
            "name = \"orch-store\"\nversion = \"0.0.1\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        assert_eq!(
            lock_rules(&registry),
            vec![Rule::NotLocal, Rule::LockMismatch]
        );
    }
}
