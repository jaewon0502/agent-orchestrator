//! The packages of a design in the manifest of its project (DESIGN.md §24.3, §25.3 step 3). A
//! person can go back to the design and have it prepared again. What orch wrote for the one before
//! is known by its text then, and goes or changes only as long as nobody changed that. What a
//! person wrote stays as it is, with the version it has.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use orch_contract::{Ecosystem, PackageChange};
use orch_store::{Connection, StoreError, read};
use serde::{Deserialize, Serialize};

use super::{confirmed, draft};
use crate::dependencies::{self, python_name};
use crate::manager::engine::Result;
use crate::manager::envcache::{Written, entry};
use crate::manager::worker_status::MissingDependency;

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

fn same(ecosystem: Ecosystem, one: &str, other: &str) -> bool {
    match ecosystem {
        Ecosystem::Pypi => python_name(one) == python_name(other),
        _ => one == other,
    }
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
    let named = |all: &[MissingDependency], of: &Wrote| {
        all.iter()
            .any(|p| p.ecosystem == of.ecosystem && same(of.ecosystem, &p.name, &of.name))
    };
    let own = |w: &&Wrote| entry(folder, w.ecosystem, &w.name).as_ref() == Some(&w.entry);
    let mut mine: Vec<Wrote> = wrote.iter().filter(own).cloned().collect();
    let mut files = BTreeMap::new();
    let (keep, drop): (Vec<Wrote>, Vec<Wrote>) = mine.into_iter().partition(|w| named(wanted, w));
    mine = keep;
    for old in drop {
        if named(others, &old) {
            continue;
        }
        let gone = remove(folder, &old, change)?;
        if gone.is_empty() {
            mine.push(old);
        }
        files.extend(gone);
    }
    for asked in wanted {
        let is_it =
            |w: &Wrote| w.ecosystem == asked.ecosystem && same(w.ecosystem, &w.name, &asked.name);
        let old = mine.iter().position(is_it).map(|at| mine.remove(at));
        let there = entry(folder, asked.ecosystem, &asked.name);
        match old {
            // Another version of the package may be there by now, which stays with the same design.
            Some(old) if old.spec == asked.spec() => {
                mine.push(old);
                continue;
            }
            // A package manager may keep the old version when it is asked for none.
            Some(old) if asked.version_spec.is_none() => {
                files.extend(remove(folder, &old, change)?);
            }
            Some(_) => {}
            None if there.is_some() => continue,
            None => {}
        }
        files.extend(change(asked)?);
        if let Some(entry) = entry(folder, asked.ecosystem, &asked.name) {
            mine.push(Wrote {
                ecosystem: asked.ecosystem,
                name: asked.name.clone(),
                spec: asked.spec(),
                entry,
            });
        }
    }
    Ok(Settled { files, wrote: mine })
}

/// Take `old` out again. Go takes a module out by changing every other one that needs it, so
/// nothing is done where that would change what a person asked for.
fn remove<E>(
    folder: &Path,
    old: &Wrote,
    change: &mut dyn FnMut(&MissingDependency) -> std::result::Result<Written, E>,
) -> std::result::Result<Written, E> {
    let asked = MissingDependency {
        ecosystem: old.ecosystem,
        name: old.name.clone(),
        version_spec: None,
        change: PackageChange::Remove,
        reason: String::new(),
    };
    if old.ecosystem != Ecosystem::Go {
        return change(&asked);
    }
    let kept = ["go.mod", "go.sum"].map(|name| (folder.join(name), fs::read(folder.join(name))));
    let required = || -> BTreeSet<String> {
        let text = fs::read_to_string(folder.join("go.mod")).unwrap_or_default();
        let mut all = dependencies::required(&text);
        all.retain(|line| !old.entry.ends_with(line.as_str()));
        all
    };
    let before = required();
    let files = change(&asked)?;
    if before.is_subset(&required()) {
        return Ok(files);
    }
    for (path, data) in kept {
        let _ = match data {
            Ok(data) => fs::write(path, data),
            Err(_) => fs::remove_file(path),
        };
    }
    Ok(Vec::new())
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
}
