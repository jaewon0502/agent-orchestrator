//! The packages of a design in the manifest of its project (DESIGN.md §24.3, §25.3 step 3). A
//! person can go back to the design and have it prepared again. What orch wrote for the one before
//! is known by its text then, and goes or changes only as long as nobody changed that. What a
//! person wrote stays as it is, with the version it has.

use std::collections::BTreeMap;
use std::path::Path;
use std::{fs, io};

use orch_contract::{Ecosystem, PackageChange};
use orch_store::{Connection, StoreError, read};
use serde::{Deserialize, Serialize};

use super::{confirmed, draft};
use crate::dependencies::{self, Entry, crate_name, python_name};
use crate::manager::engine::Result;
use crate::manager::envcache::{Written, entry};
use crate::manager::worker_status::MissingDependency;
use crate::stacks::Stack;

/// A package that a preparation put into a manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Wrote {
    ecosystem: Ecosystem,
    name: String,
    /// What was asked of the package manager.
    spec: String,
    /// What the manifest said of it then.
    entry: String,
}

/// What a preparation did to the manifest.
pub(super) struct Settled {
    /// The files that changed, with what is in them now.
    pub files: BTreeMap<String, Vec<u8>>,
    pub wrote: Vec<Wrote>,
}

/// Where [`Wrote`] is kept for a goal.
pub(super) fn key(goal_id: &str) -> String {
    format!("goal:{goal_id}:packages")
}

/// What the last preparation of the goal wrote. Nothing is known of what another one wrote.
pub(super) fn wrote(conn: &Connection, goal_id: &str) -> Result<Vec<Wrote>> {
    let kept = read::kv_get(conn, &key(goal_id))?;
    let kept = kept.and_then(|v| serde_json::from_value(v).ok());
    Ok(kept.unwrap_or_default())
}

/// The packages in the designs of the other goals of the repository, which need them too.
pub(super) fn of_others(
    conn: &Connection,
    repo_id: &str,
    goal_id: &str,
) -> Result<Vec<MissingDependency>> {
    let ids = || -> std::result::Result<Vec<String>, StoreError> {
        let mut query = conn.prepare(
            "SELECT id FROM goals WHERE repo_id = ? AND id <> ? AND state <> 'cancelled'",
        )?;
        let ids = query.query_map((repo_id, goal_id), |r| r.get(0))?;
        Ok(ids.collect::<std::result::Result<_, _>>()?)
    };
    let mut found = Vec::new();
    for id in ids()? {
        if let Some(design) = confirmed(conn, &id)? {
            let packages = design.contracts.environment.packages.iter();
            found.extend(packages.map(draft::added));
        }
    }
    Ok(found)
}

/// `text` in the one spelling of what its package manager does not tell from others.
fn plain(ecosystem: Ecosystem, text: &str) -> String {
    match ecosystem {
        Ecosystem::Pypi => text.replace(['_', '.'], "-").to_ascii_lowercase(),
        Ecosystem::Crates => crate_name(text),
        _ => text.to_owned(),
    }
}

fn same(ecosystem: Ecosystem, one: &str, other: &str) -> bool {
    match ecosystem {
        Ecosystem::Pypi => python_name(one) == python_name(other),
        _ => plain(ecosystem, one) == plain(ecosystem, other),
    }
}

/// Whether one of `all` is the package `of`, or in the same Go module, which `key` is then.
fn needed(all: &[MissingDependency], of: &Wrote, key: &str) -> bool {
    all.iter().filter(|p| p.ecosystem == of.ecosystem).any(|p| {
        let in_module = || {
            let below = p.name.strip_prefix(key);
            below.is_some_and(|b| b.is_empty() || b.starts_with('/'))
        };
        same(p.ecosystem, &p.name, &of.name) || p.ecosystem == Ecosystem::Go && in_module()
    })
}

/// Bring the manifest of the project in `folder` to the `wanted` packages, where an earlier
/// preparation `wrote` some and `others` need some. `change` has the package manager make one
/// change.
pub(super) fn settle<E>(
    folder: &Path,
    wanted: &[MissingDependency],
    wrote: &[Wrote],
    others: &[MissingDependency],
    change: &mut dyn FnMut(&MissingDependency) -> std::result::Result<Written, E>,
) -> std::result::Result<Settled, E> {
    let own = |w: &Wrote| {
        let there = entry(folder, w.ecosystem, &w.name)?;
        (there.text == w.entry).then(|| (w.clone(), there.key))
    };
    // Before anything is changed: taking one out can move another.
    let own: Vec<_> = wrote.iter().filter_map(own).collect();
    let mut files = BTreeMap::new();
    let mut mine = Vec::new();
    for (old, key) in own {
        // The checks of the repository run by its test runner, whatever a later design says.
        let runs = Stack::of(&old.name).is_some_and(|s| s.ecosystem() == old.ecosystem);
        if runs || needed(wanted, &old, &key) {
            mine.push(old);
        } else if !needed(others, &old, &key) {
            let gone = remove(folder, &old, change)?;
            if gone.is_empty() {
                mine.push(old);
            }
            files.extend(gone);
        }
    }
    for asked in wanted {
        let is_it =
            |w: &Wrote| w.ecosystem == asked.ecosystem && same(w.ecosystem, &w.name, &asked.name);
        let old = mine.iter().position(is_it).map(|at| mine.remove(at));
        let said = plain(asked.ecosystem, &asked.spec());
        let before = entry(folder, asked.ecosystem, &asked.name);
        match &old {
            // Another version of the package may be there by now, which stays with the same design.
            Some(old) if plain(old.ecosystem, &old.spec) == said => {
                mine.push(old.clone());
                continue;
            }
            // A package manager may keep the old version when it is asked for none.
            Some(old) if asked.version_spec.is_none() => {
                files.extend(remove(folder, old, change)?);
            }
            None if before.as_ref().is_some_and(|e| e.there) => continue,
            _ => {}
        }
        files.extend(match old {
            Some(_) => change(asked)?,
            None => add(folder, asked, before.as_ref(), change)?,
        });
        let now = entry(folder, asked.ecosystem, &asked.name);
        // What was there in the same words is not of this preparation.
        if let Some(now) = now.filter(|now| old.is_some() || before.as_ref() != Some(now)) {
            mine.push(Wrote {
                ecosystem: asked.ecosystem,
                name: asked.name.clone(),
                spec: asked.spec(),
                entry: now.text,
            });
        }
    }
    // One change can move what another one wrote: `go get` raises what a module needs.
    mine.retain_mut(|w| {
        let now = entry(folder, w.ecosystem, &w.name);
        now.is_some_and(|now| {
            w.entry = now.text;
            true
        })
    });
    Ok(Settled { files, wrote: mine })
}

/// Add `asked`, which the manifest does not give the project yet, whatever it says of it `before`.
/// `go get` takes the newest version where none is named. One that the module has already stays, and
/// so does that of a module a person asked for, where the package is in it.
fn add<E>(
    folder: &Path,
    asked: &MissingDependency,
    before: Option<&Entry>,
    change: &mut dyn FnMut(&MissingDependency) -> std::result::Result<Written, E>,
) -> std::result::Result<Written, E> {
    let required = before
        .filter(|_| asked.ecosystem == Ecosystem::Go)
        .and_then(|before| {
            let named = format!("require {} ", before.key);
            let (_, version) = before.text.lines().find_map(|l| l.split_once(&named))?;
            Some((&before.key, version))
        });
    let Some((module, version)) = required else {
        return change(asked);
    };
    let mut asked = asked.clone();
    if *module == asked.name && asked.version_spec.is_none() {
        asked.version_spec = Some(version.to_owned());
    }
    let there = Go::read(folder);
    let files = change(&asked)?;
    let now = entry(folder, asked.ecosystem, &asked.name);
    if there.keeps("") || now.is_none_or(|now| now.key != *module) {
        return Ok(files);
    }
    there.restore();
    Ok(Vec::new())
}

/// Take `old` out again. Go takes a module out by changing every other one that needs it, so
/// nothing is done where that would change what a person asked for.
fn remove<E>(
    folder: &Path,
    old: &Wrote,
    change: &mut dyn FnMut(&MissingDependency) -> std::result::Result<Written, E>,
) -> std::result::Result<Written, E> {
    let there = entry(folder, old.ecosystem, &old.name);
    let asked = MissingDependency {
        ecosystem: old.ecosystem,
        // As the manifest has it: cargo wants that very name, and Go a module.
        name: match old.ecosystem {
            Ecosystem::Crates | Ecosystem::Go => there.map(|e| e.key),
            _ => None,
        }
        .unwrap_or_else(|| old.name.clone()),
        version_spec: None,
        change: PackageChange::Remove,
        reason: String::new(),
    };
    if old.ecosystem != Ecosystem::Go {
        return change(&asked);
    }
    let there = Go::read(folder);
    let files = change(&asked)?;
    if there.keeps(&old.entry) {
        return Ok(files);
    }
    there.restore();
    Ok(Vec::new())
}

/// The files of a Go module as they were before a change.
struct Go<'a> {
    folder: &'a Path,
    files: [(&'static str, io::Result<Vec<u8>>); 2],
}

impl<'a> Go<'a> {
    fn read(folder: &'a Path) -> Self {
        let files = ["go.mod", "go.sum"].map(|name| (name, fs::read(folder.join(name))));
        Self { folder, files }
    }

    /// Whether everything a person asked for is still as it was. The lines of `own` are not theirs.
    fn keeps(&self, own: &str) -> bool {
        let required = |text: &[u8]| dependencies::required(&String::from_utf8_lossy(text));
        let before = self.files[0].1.as_deref().map(required).unwrap_or_default();
        let now = fs::read(self.folder.join("go.mod"));
        let now = now.as_deref().map(required).unwrap_or_default();
        let mut theirs = before.iter();
        theirs.all(|line| now.contains(line) || own.lines().any(|own| own.ends_with(line.as_str())))
    }

    fn restore(self) {
        for (name, data) in self.files {
            let path = self.folder.join(name);
            let _ = match data {
                Ok(data) => fs::write(path, data),
                Err(_) => fs::remove_file(path),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(ecosystem: Ecosystem, wanted: &[(&str, &str)]) -> Vec<MissingDependency> {
        let one = |(name, version): &(&str, &str)| MissingDependency {
            ecosystem,
            name: (*name).to_owned(),
            version_spec: (!version.is_empty()).then(|| (*version).to_owned()),
            change: PackageChange::Add,
            reason: String::new(),
        };
        wanted.iter().map(one).collect()
    }

    /// How each manifest starts, and how it names a package in a version.
    const KINDS: [(Ecosystem, &str, &str, &str, &str); 5] = [
        (
            Ecosystem::Pypi,
            "requirements.txt",
            "",
            "NAME==VERSION\n",
            "",
        ),
        (
            Ecosystem::Pypi,
            "pyproject.toml",
            "[project]\ndependencies = [\n",
            "  \"NAME==VERSION\",\n",
            "]\n",
        ),
        (
            Ecosystem::Npm,
            "package.json",
            "{\"dependencies\": {\n\"own\": \"1\"\n",
            ",\"NAME\": \"VERSION\"\n",
            "}}\n",
        ),
        (
            Ecosystem::Go,
            "go.mod",
            "module x\nrequire (\n",
            "\tNAME VERSION\n",
            ")\n",
        ),
        (
            Ecosystem::Crates,
            "Cargo.toml",
            "[dependencies]\n",
            "NAME = \"VERSION\"\n",
            "",
        ),
    ];

    /// In every manifest what orch wrote follows the design, and what a person wrote stays.
    #[test]
    fn only_what_orch_wrote_and_nobody_changed_follows_the_design() {
        for (ecosystem, file, head, line, tail) in KINDS {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path().join(file);
            let text = |lines: &[(&str, &str)]| {
                let line = |(name, version): &(&str, &str)| {
                    line.replace("NAME", name).replace("VERSION", version)
                };
                let lines: String = lines.iter().map(line).collect();
                format!("{head}{lines}{tail}")
            };
            // Stands in for the package manager: it takes the newest version, 9, when none is named.
            let start = |name: &str| line.split("VERSION").next().unwrap().replace("NAME", name);
            let mut change = |asked: &MissingDependency| -> std::result::Result<Written, ()> {
                let old = fs::read_to_string(&at).unwrap();
                let version = asked.version_spec.as_deref().unwrap_or("9");
                let new = line
                    .replace("NAME", &asked.name)
                    .replace("VERSION", version);
                let mut body = old[head.len()..old.len() - tail.len()].to_owned();
                let rest = body.split_inclusive('\n');
                body = rest
                    .filter(|l| !l.starts_with(&start(&asked.name)))
                    .collect();
                if asked.change == PackageChange::Add {
                    body.push_str(&new);
                }
                let text = format!("{head}{body}{tail}");
                fs::write(&at, &text).unwrap();
                Ok(vec![(file.to_owned(), text.into_bytes())])
            };
            let mut wrote = Vec::new();
            let mut prepare = |wanted: &[(&str, &str)], others: &[(&str, &str)]| {
                let (wanted, others) = (asked(ecosystem, wanted), asked(ecosystem, others));
                let done = settle(dir.path(), &wanted, &wrote, &others, &mut change).unwrap();
                wrote = done.wrote;
                (fs::read_to_string(&at).unwrap(), done.files.len())
            };

            fs::write(&at, text(&[("p", "1")])).unwrap();
            let (now, changed) = prepare(&[("a", "1"), ("b", ""), ("c", "2")], &[]);
            assert_eq!(now, text(&[("p", "1"), ("a", "1"), ("b", "9"), ("c", "2")]));
            assert_eq!(changed, 1);
            // The same again asks for nothing, so no version moves.
            let (_, changed) = prepare(&[("a", "1"), ("b", ""), ("c", "2")], &[]);
            assert_eq!(changed, 0);
            // Another version, one package less, and one without the version it had.
            let (now, _) = prepare(&[("p", ""), ("a", "2"), ("c", "")], &[]);
            assert_eq!(now, text(&[("p", "1"), ("a", "2"), ("c", "9")]), "{file}");
            // A person writes a version and a package.
            fs::write(&at, text(&[("p", "1"), ("a", "3"), ("c", "9"), ("q", "4")])).unwrap();
            let (now, _) = prepare(&[("a", ""), ("q", "5"), ("d", ""), ("e", "")], &[]);
            let theirs = [("p", "1"), ("a", "3"), ("q", "4")];
            let with = [&theirs[..], &[("d", "9"), ("e", "9")]].concat();
            assert_eq!(now, text(&with), "{file}");
            // Another goal needs one of those that this one does without now.
            let (now, _) = prepare(&[], &[("e", "")]);
            let with = [&theirs[..], &[("e", "9")]].concat();
            assert_eq!(now, text(&with), "{file}");
        }
    }

    /// `go get x@none` takes away or changes every module that needs `x`.
    #[test]
    fn a_go_module_that_another_one_needs_stays() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("go.mod");
        let before = "module x\nrequire (\n\tp v1.0.0\n\ta v1.0.0\n\tz v0.1.0 // indirect\n)\n";
        for (after, taken) in [
            ("module x\n\nrequire p v0.9.0\n", false),
            ("module x\n", false),
            ("module x\n\nrequire p v1.0.0\n", true),
        ] {
            fs::write(&at, before).unwrap();
            let wrote = [Wrote {
                ecosystem: Ecosystem::Go,
                name: "a".to_owned(),
                spec: "a".to_owned(),
                entry: "go.mod: require a v1.0.0".to_owned(),
            }];
            let mut change = |_: &MissingDependency| -> std::result::Result<Written, ()> {
                fs::write(&at, after).unwrap();
                Ok(vec![("go.mod".to_owned(), after.into())])
            };
            let done = settle(dir.path(), &[], &wrote, &[], &mut change).unwrap();
            let now = fs::read_to_string(&at).unwrap();
            assert_eq!(now, if taken { after } else { before });
            assert_eq!(done.files.is_empty(), !taken);
            assert_eq!(done.wrote.len(), usize::from(!taken));
        }
    }

    /// A manager of packages that writes each time what `says` gives for what it is asked.
    fn settled(
        file: &Path,
        wanted: &[MissingDependency],
        wrote: &[Wrote],
        says: &dyn Fn(&str) -> Option<String>,
    ) -> (Vec<String>, Vec<Wrote>) {
        let mut all = Vec::new();
        let mut change = |asked: &MissingDependency| -> std::result::Result<Written, ()> {
            let verb = match asked.change {
                PackageChange::Remove => "remove ",
                _ => "",
            };
            let what = format!("{verb}{}", asked.spec());
            let new = says(&what);
            all.push(what);
            let Some(new) = new else {
                return Ok(Vec::new());
            };
            fs::write(file, &new).unwrap();
            let name = file.file_name().unwrap().to_str().unwrap();
            Ok(vec![(name.to_owned(), new.into_bytes())])
        };
        let folder = file.parent().unwrap();
        let done = settle(folder, wanted, wrote, &[], &mut change).unwrap();
        (all, done.wrote)
    }

    /// A bound, another source or a dependency of tests does not give a package to the project.
    #[test]
    fn a_package_that_a_manifest_only_mentions_is_added() {
        use Ecosystem::{Crates, Go, Npm, Pypi};
        let uv = |table: &str| format!("[project]\nname = \"m\"\n{table}\n");
        let go = |line: &str| format!("module m\n\n{line}\n");
        for (ecosystem, file, text, name, asks) in [
            (
                Pypi,
                "pyproject.toml",
                uv("[tool.uv]\nconstraint-dependencies = [\"p<2\"]"),
                "p",
                "p",
            ),
            (
                Pypi,
                "pyproject.toml",
                uv("[tool.uv]\noverride-dependencies = [\"p<2\"]"),
                "p",
                "p",
            ),
            (
                Pypi,
                "pyproject.toml",
                uv("[tool.uv.sources]\np = { path = \"x\" }"),
                "p",
                "p",
            ),
            (
                Pypi,
                "pyproject.toml",
                uv("[dependency-groups]\ndev = [\"p<2\"]"),
                "p",
                "",
            ),
            (
                Pypi,
                "pyproject.toml",
                uv("dependencies = [\"p<2\"]"),
                "p",
                "",
            ),
            (
                Npm,
                "package.json",
                r#"{"overrides": {"p": "1"}}"#.to_owned(),
                "p",
                "p",
            ),
            (
                Npm,
                "package.json",
                r#"{"resolutions": {"p": "1"}}"#.to_owned(),
                "p",
                "p",
            ),
            (
                Npm,
                "package.json",
                r#"{"devDependencies": {"p": "1"}}"#.to_owned(),
                "p",
                "",
            ),
            (
                Go,
                "go.mod",
                go("exclude x.org/p v1.0.0"),
                "x.org/p",
                "x.org/p",
            ),
            (
                Go,
                "go.mod",
                go("replace x.org/p => ../p"),
                "x.org/p",
                "x.org/p",
            ),
            // The version that another module needs, and not the newest.
            (
                Go,
                "go.mod",
                go("require x.org/p v1.0.0 // indirect"),
                "x.org/p",
                "x.org/p@v1.0.0",
            ),
            (Go, "go.mod", go("require x.org/p v1.0.0"), "x.org/p", ""),
            (
                Crates,
                "Cargo.toml",
                "[dev-dependencies]\np = \"1\"\n".to_owned(),
                "p",
                "p",
            ),
            (
                Crates,
                "Cargo.toml",
                "[build-dependencies]\np = \"1\"\n".to_owned(),
                "p",
                "p",
            ),
            (
                Crates,
                "Cargo.toml",
                "[target.'cfg(windows)'.dependencies]\np = \"1\"\n".to_owned(),
                "p",
                "p",
            ),
            (
                Crates,
                "Cargo.toml",
                "[dependencies]\np = \"1\"\n".to_owned(),
                "p",
                "",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path().join(file);
            fs::write(&at, &text).unwrap();
            let (all, wrote) = settled(&at, &asked(ecosystem, &[(name, "")]), &[], &|_| None);
            assert_eq!(all.concat(), asks, "{text}");
            assert_eq!(wrote, [], "{text}");
        }
    }

    /// `go get` of a package raises the module it is in, and one below that is a module of its own.
    #[test]
    fn a_go_package_leaves_the_version_of_the_module_a_person_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("go.mod");
        let theirs = "module m\n\nrequire x.org/p v1.0.0\n";
        let raised = "module m\n\nrequire x.org/p v1.9.0\n";
        let nested =
            "module m\n\nrequire x.org/p v1.9.0\n\nrequire x.org/p/s3 v1.0.0 // indirect\n";
        for (new, stays) in [(raised, theirs), (nested, nested)] {
            fs::write(&at, theirs).unwrap();
            let wanted = asked(Ecosystem::Go, &[("x.org/p/s3", "")]);
            let (all, wrote) = settled(&at, &wanted, &[], &|_| Some(new.to_owned()));
            assert_eq!(all, ["x.org/p/s3"]);
            assert_eq!(fs::read_to_string(&at).unwrap(), stays);
            assert_eq!(wrote.len(), usize::from(stays == nested));
        }
    }

    /// cargo writes `serde_json` where it is asked for `serde-json`, and takes out only that.
    #[test]
    fn a_crate_goes_by_the_name_it_has_in_the_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("Cargo.toml");
        fs::write(&at, "[dependencies]\n").unwrap();
        let says = |what: &str| {
            Some(match what {
                "serde-json" => "[dependencies]\nserde_json = \"1\"\n".to_owned(),
                _ => "[dependencies]\n".to_owned(),
            })
        };
        let named = |name| asked(Ecosystem::Crates, &[(name, "")]);
        let (all, wrote) = settled(&at, &named("serde-json"), &[], &says);
        assert_eq!(all, ["serde-json"]);
        let (all, wrote) = settled(&at, &named("serde_json"), &wrote, &says);
        assert_eq!(all, [""; 0]);
        let (all, wrote) = settled(&at, &[], &wrote, &says);
        assert_eq!(all, ["remove serde_json"]);
        assert_eq!(wrote, []);
    }

    /// `go get` of one module raises another one that it needs.
    #[test]
    fn a_module_that_a_later_one_raised_is_still_of_the_preparation() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("go.mod");
        fs::write(&at, "module m\n").unwrap();
        let says = |what: &str| {
            let lines = match what {
                "x.org/a@v1.0.0" => "require x.org/a v1.0.0 // indirect\n",
                "x.org/b" => "require x.org/a v1.2.0 // indirect\nrequire x.org/b v1.0.0\n",
                "remove x.org/a" => "require x.org/b v1.0.0\n",
                _ => "",
            };
            Some(format!("module m\n{lines}"))
        };
        let wanted = asked(Ecosystem::Go, &[("x.org/a", "v1.0.0"), ("x.org/b", "")]);
        let (_, wrote) = settled(&at, &wanted, &[], &says);
        let (all, wrote) = settled(&at, &[], &wrote, &says);
        assert_eq!(all, ["remove x.org/a", "remove x.org/b"]);
        assert_eq!(wrote, []);
    }

    /// What a person writes beside an entry makes it theirs. What Go writes there does not.
    #[test]
    fn an_entry_with_a_remark_of_a_person_stays() {
        for (ecosystem, file, new, noted, stays) in [
            (
                Ecosystem::Pypi,
                "requirements.txt",
                "p\n",
                "p  # keep\n",
                true,
            ),
            (
                Ecosystem::Pypi,
                "pyproject.toml",
                "[project]\ndependencies = [\n  \"p>=1\",\n]\n",
                "[project]\ndependencies = [\n  \"p>=1\", # keep\n]\n",
                true,
            ),
            (
                Ecosystem::Crates,
                "Cargo.toml",
                "[dependencies]\np = \"1\"\n",
                "[dependencies]\np = \"1\" # keep\n",
                true,
            ),
            (
                Ecosystem::Go,
                "go.mod",
                "module m\nrequire p v1.0.0 // indirect\n",
                "module m\nrequire p v1.0.0 // indirect; keep\n",
                true,
            ),
            (
                Ecosystem::Go,
                "go.mod",
                "module m\nrequire p v1.0.0 // indirect\n",
                "module m\nrequire p v1.0.0\n",
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path().join(file);
            let head = new.lines().next().unwrap();
            let empty = if head == "p" { "" } else { head };
            fs::write(&at, empty).unwrap();
            let wanted = asked(ecosystem, &[("p", "")]);
            let says = |what: &str| Some(if what == "p" { new } else { empty }.to_owned());
            let (_, wrote) = settled(&at, &wanted, &[], &says);
            assert_eq!(wrote.len(), 1, "{new}");
            fs::write(&at, noted).unwrap();
            let (all, wrote) = settled(&at, &[], &wrote, &says);
            assert_eq!(all.is_empty(), stays, "{noted}");
            assert_eq!(wrote, [], "{noted}");
        }
    }

    /// The first preparation of a repository chooses the runner of its tests, and only that one.
    #[test]
    fn the_test_runner_stays_when_the_next_design_does_not_name_it() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("package.json");
        fs::write(&at, "{}").unwrap();
        let says = |what: &str| {
            let version = what.strip_prefix("vitest@").unwrap_or("3");
            let named = format!(r#"{{"devDependencies": {{"vitest": "{version}"}}}}"#);
            Some(if what.starts_with("remove") {
                "{}".to_owned()
            } else {
                named
            })
        };
        let named = |version| asked(Ecosystem::Npm, &[("vitest", version)]);
        let (_, wrote) = settled(&at, &named(""), &[], &says);
        let (all, wrote) = settled(&at, &[], &wrote, &says);
        assert_eq!(all, [""; 0]);
        let (all, _) = settled(&at, &named("4"), &wrote, &says);
        assert_eq!(all, ["vitest@4"]);
    }
}
