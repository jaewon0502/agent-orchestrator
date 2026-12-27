//! Dependency entries and lock files are the manager's (DESIGN.md §9.3, §27.9, X27): what of
//! them a change of a file touches.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::casefold::casefold;

/// Written by a package manager from the entries of a manifest.
const LOCK_FILES: [&str; 11] = [
    "uv.lock",
    "poetry.lock",
    "pdm.lock",
    "pipfile.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "go.sum",
];
/// Files below these folders are data of tests. No package manager reads them.
const DATA_DIRS: [&str; 3] = ["fixtures", "__fixtures__", "testdata"];

/// The name of the package that `text` asks for, a name or a line of `requirements.txt`, in the
/// one spelling all others of it stand for: PyPI does not tell `Import_Linter` from
/// `import-linter`.
#[must_use]
pub(crate) fn python_name(text: &str) -> String {
    let end = |c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c));
    let name = text.trim().split(end).next().unwrap_or_default();
    let mut plain = String::new();
    for c in name.chars() {
        match c {
            '-' | '_' | '.' if plain.ends_with('-') => {}
            '-' | '_' | '.' => plain.push('-'),
            c => plain.push(c.to_ascii_lowercase()),
        }
    }
    plain
}

const PACKAGE_JSON: [&str; 9] = [
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
    "bundleDependencies",
    "bundledDependencies",
    "overrides",
    "resolutions",
    "pnpm",
];
const PYPROJECT: [&[&str]; 13] = [
    &["project", "dependencies"],
    &["project", "optional-dependencies"],
    &["dependency-groups"],
    &["tool", "uv", "dev-dependencies"],
    &["tool", "uv", "sources"],
    &["tool", "uv", "index"],
    &["tool", "uv", "constraint-dependencies"],
    &["tool", "uv", "override-dependencies"],
    &["tool", "poetry", "dependencies"],
    &["tool", "poetry", "dev-dependencies"],
    &["tool", "poetry", "group"],
    &["tool", "poetry", "source"],
    &["tool", "pdm", "dev-dependencies"],
];
const CARGO_TABLES: [&str; 5] = [
    "dependencies",
    "dev-dependencies",
    "build-dependencies",
    "patch",
    "replace",
];

#[derive(Clone, Copy)]
enum File {
    Lock,
    CargoLock,
    PackageJson,
    Pyproject,
    Requirements,
    CargoToml,
    GoMod,
}

fn file(path: &str) -> Option<File> {
    let path = casefold(path);
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
    if dirs.split('/').any(|d| DATA_DIRS.contains(&d)) {
        return None;
    }
    let list = |n: &str| n.starts_with("requirements") || n.starts_with("constraints");
    match name {
        "cargo.lock" => Some(File::CargoLock),
        "package.json" => Some(File::PackageJson),
        "pyproject.toml" => Some(File::Pyproject),
        "cargo.toml" => Some(File::CargoToml),
        "go.mod" => Some(File::GoMod),
        n if LOCK_FILES.contains(&n) => Some(File::Lock),
        n if n.ends_with(".txt") && (list(n) || dirs.ends_with("requirements")) => {
            Some(File::Requirements)
        }
        _ => None,
    }
}

/// What a manifest says of one package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// A line for each place that names it, and for each remark a person put beside one.
    pub text: String,
    /// What the manifest calls it: a crate can have another name there, and a Go package is in a
    /// module.
    pub key: String,
    /// Whether the project has the package by it. A bound on its version, another place to take it
    /// from, or what only the tests of a crate or another module need gives it to nobody.
    pub there: bool,
}

/// What the manifest `path` with `data` says of the package `name`. `None` when it does not name
/// it.
#[must_use]
pub(crate) fn entry(path: &str, data: &[u8], name: &str) -> Option<Entry> {
    let file = file(path)?;
    let text = String::from_utf8_lossy(data);
    let python = python_name(name);
    let mut key = name.to_owned();
    let mut lines: Vec<String> = Vec::new();
    let there = match file {
        File::Requirements => {
            let all = text.lines().map(str::trim);
            // With the remark of a person: it goes with the line.
            lines.extend(all.filter(|l| python_name(l) == python).map(str::to_owned));
            true
        }
        File::Pyproject => {
            let value = |leaf: &str| serde_json::from_str::<String>(leaf).unwrap_or_default();
            let names = |entry: &String| {
                let (at, leaf) = entry.split_once('=').unwrap_or((entry, ""));
                // These have the name as a key, where the others have it in the text.
                let keyed = at.starts_with("tool.poetry") || at.starts_with("tool.uv.sources");
                let mut keys = at.split('/').skip(1);
                python_name(&value(leaf)) == python
                    || keyed && keys.any(|k| python_name(k) == python)
            };
            lines.extend(entries(file, Some(data)).into_iter().filter(names));
            // An environment has every group and extra.
            const NO_PACKAGE: [&str; 5] = [
                "tool.uv.sources",
                "tool.uv.index",
                "tool.uv.constraint-dependencies",
                "tool.uv.override-dependencies",
                "tool.poetry.source",
            ];
            let gives = |l: &String| !NO_PACKAGE.iter().any(|at| l.starts_with(at));
            lines.iter().any(gives)
        }
        File::PackageJson => {
            let names = |entry: &String| {
                let rest = entry
                    .split_once('/')
                    .and_then(|(_, r)| r.strip_prefix(name));
                rest.is_some_and(|rest| rest.starts_with(['/', '=']))
            };
            lines.extend(entries(file, Some(data)).into_iter().filter(names));
            lines.iter().any(|l| {
                let section = l.split('/').next().unwrap_or_default();
                PACKAGE_JSON[..4].contains(&section)
            })
        }
        File::GoMod => {
            let all = entries(file, Some(data));
            let module = |entry: &String| entry.split_whitespace().nth(1).map(str::to_owned);
            let holds = |module: &String| {
                let below = name.strip_prefix(module.as_str());
                below.is_some_and(|b| b.is_empty() || b.starts_with('/'))
            };
            // The nearest one: a module can have another one below it.
            let modules = all.iter().filter_map(module).filter(holds);
            key = modules.max_by_key(String::len)?;
            let asked = required(&text);
            lines.extend(all.into_iter().filter(|e| module(e).as_ref() == Some(&key)));
            key == name && lines.iter().any(|l| asked.contains(l))
        }
        File::CargoToml => {
            let doc: toml::Table = text.parse().ok()?;
            lines = crates(&doc, name);
            let own = lines.iter().find_map(|l| {
                let (key, _) = l.strip_prefix("dependencies/")?.split_once('=')?;
                Some(key.to_owned())
            });
            key = own.clone().unwrap_or(key);
            own.is_some()
        }
        File::CargoLock | File::Lock => false,
    };
    if lines.is_empty() {
        return None;
    }
    let named = |word: &str| match file {
        File::Pyproject => python_name(word) == python,
        File::CargoToml => crate_name(word) == crate_name(name),
        _ => word == key,
    };
    if !matches!(file, File::Requirements | File::PackageJson) {
        lines.extend(remarks(file, &text, &named));
    }
    Some(Entry {
        text: lines.join("\n"),
        key,
        there,
    })
}

/// The remarks on the lines of a manifest that have a word which is `named`. The one that Go itself
/// writes and takes away is none.
fn remarks(file: File, text: &str, named: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mark = match file {
        File::GoMod => "//",
        _ => "#",
    };
    let between = |c: char| c.is_whitespace() || "\"'=<>!~;,()[]{}".contains(c);
    let lines = text.lines().filter_map(|l| l.split_once(mark));
    let of_it = lines.filter(|(code, _)| code.split(between).any(named));
    let said = of_it.map(|(_, said)| {
        let said = said.trim();
        let own = matches!(file, File::GoMod).then(|| said.strip_prefix("indirect"));
        own.flatten().unwrap_or(said).trim_start_matches([';', ' '])
    });
    let said = said.filter(|said| !said.is_empty());
    said.map(|said| format!("{mark} {said}")).collect()
}

/// The one spelling of the name of a crate that cargo does not tell from the others.
#[must_use]
pub(crate) fn crate_name(name: &str) -> String {
    name.replace('_', "-").to_ascii_lowercase()
}

/// The dependencies of a `Cargo.toml`, those of a target included, that are the crate `name`. What
/// a workspace names for its members is none yet.
fn crates(table: &toml::Table, name: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, value) in table {
        let Some(inner) = value.as_table() else {
            continue;
        };
        if at == "target" {
            for one in inner.values().filter_map(toml::Value::as_table) {
                found.extend(crates(one, name).into_iter().map(|e| format!("target/{e}")));
            }
        }
        if !CARGO_TABLES[..3].contains(&at.as_str()) {
            continue;
        }
        for (key, spec) in inner {
            let renamed = spec.get("package").and_then(toml::Value::as_str);
            if crate_name(renamed.unwrap_or(key)) == crate_name(name) {
                found.push(format!("{at}/{key}={spec}"));
            }
        }
    }
    found
}

/// Whether a file of this name can hold what only the manager changes.
#[must_use]
pub fn watched(path: &str) -> bool {
    file(path).is_some()
}

/// Whether a change of `path` from `old` to `new` touches a dependency entry or a lock file.
/// `None` is a file that is not there.
#[must_use]
pub fn changed(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> bool {
    let Some(file) = file(path) else {
        return false;
    };
    old != new && entries(file, old) != entries(file, new)
}

/// One text for each entry. A manifest that does not parse is one entry, so that it differs
/// from any that does.
fn entries(file: File, data: Option<&[u8]>) -> BTreeSet<String> {
    let Some(data) = data else {
        return BTreeSet::new();
    };
    let text = String::from_utf8_lossy(data);
    let mut found = BTreeSet::new();
    let read = match file {
        File::Lock => None,
        File::CargoLock => text.parse().ok().map(|doc| locked(&doc, &mut found)),
        File::PackageJson => serde_json::from_str(&text).ok().map(|doc: Value| {
            for section in PACKAGE_JSON {
                flatten(section, &doc[section], &mut found);
            }
        }),
        File::Pyproject => text.parse().ok().map(|doc: toml::Table| {
            for path in PYPROJECT {
                let mut at = doc.get(path[0]);
                for key in &path[1..] {
                    at = at.and_then(|v| v.get(key));
                }
                flatten(&path.join("."), &json(at), &mut found);
            }
        }),
        File::Requirements => {
            for line in text.lines() {
                let line = line.split_once(" #").map_or(line, |(line, _)| line).trim();
                if !line.is_empty() && !line.starts_with('#') {
                    found.insert(line.to_owned());
                }
            }
            Some(())
        }
        File::CargoToml => text.parse().ok().map(|doc: toml::Table| {
            cargo("", &doc, &mut found);
        }),
        File::GoMod => {
            modules(&text, &mut found);
            Some(())
        }
    };
    if read.is_none() {
        return BTreeSet::from([text.into_owned()]);
    }
    found
}

fn json(value: Option<&toml::Value>) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

/// Each leaf of `value`, named by where it is. An empty section has none.
fn flatten(at: &str, value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Null => {}
        Value::Object(map) => {
            for (key, value) in map {
                flatten(&format!("{at}/{key}"), value, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                flatten(at, item, out);
            }
        }
        leaf => {
            out.insert(format!("{at}={leaf}"));
        }
    }
}

/// The packages of a `Cargo.lock` that come from outside: a crate of the workspace has a line
/// of its own there, which changes with its version.
fn locked(doc: &toml::Table, out: &mut BTreeSet<String>) {
    let packages = doc.get("package").and_then(toml::Value::as_array);
    for package in packages.into_iter().flatten() {
        if package.get("source").is_some() {
            let part = |k| package.get(k).map(ToString::to_string).unwrap_or_default();
            out.insert(
                ["name", "version", "source", "checksum"]
                    .map(part)
                    .join(" "),
            );
        }
    }
}

/// The dependency tables of a `Cargo.toml`, those of a workspace or a target included. A crate
/// of the same repository, or one the workspace already names, is not a new package.
fn cargo(at: &str, table: &toml::Table, out: &mut BTreeSet<String>) {
    for (key, value) in table {
        let Some(inner) = value.as_table() else {
            continue;
        };
        if !CARGO_TABLES.contains(&key.as_str()) {
            if at.is_empty() || at.starts_with("/target") {
                cargo(&format!("{at}/{key}"), inner, out);
            }
            continue;
        }
        for (name, spec) in inner {
            let own = spec.as_table().is_some_and(|t| {
                t.contains_key("workspace") || (t.contains_key("path") && !t.contains_key("git"))
            });
            if !own {
                flatten(&format!("{at}/{key}/{name}"), &json(Some(spec)), out);
            }
        }
    }
}

/// What a `go.mod` asks for by itself, without what only comes with that.
pub(crate) fn required(text: &str) -> BTreeSet<String> {
    let direct = text.lines().filter(|l| !l.contains("// indirect"));
    let mut found = BTreeSet::new();
    modules(&direct.collect::<Vec<_>>().join("\n"), &mut found);
    found.retain(|line| line.starts_with("require "));
    found
}

/// The `require`, `replace`, `exclude` and `tool` lines of a `go.mod`.
fn modules(text: &str, out: &mut BTreeSet<String>) {
    let mut block = None;
    for line in text.lines() {
        let line = line.split_once("//").map_or(line, |(line, _)| line).trim();
        if line == ")" {
            block = None;
            continue;
        }
        let words: Vec<_> = line.split_whitespace().collect();
        match (block, words.as_slice()) {
            (_, []) => {}
            (Some(verb), words) => {
                out.insert(format!("{verb} {}", words.join(" ")));
            }
            (
                None,
                [
                    verb @ ("require" | "replace" | "exclude" | "tool"),
                    rest @ ..,
                ],
            ) => {
                if rest == ["("] {
                    block = Some(*verb);
                } else {
                    out.insert(words.join(" "));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_is_found_in_every_manifest_that_names_it() {
        let python = "[project]\ndependencies = [\"Ruff==0.6.9\"]\n\
                      optional-dependencies.mypy = [\"rich\"]\n[dependency-groups]\n\
                      dev = [\"import_linter>=2\"]\n[tool.poetry.dependencies]\nattrs = \"^23\"\n";
        let node = r#"{"dependencies": {"react": "^18"}, "devDependencies": {"@a/b": "1"}}"#;
        let go = "module a\n\nrequire (\n\tgithub.com/a/b v1.0.0 // indirect\n)\n";
        let cargo = "[dependencies]\nserde_json = \"1\"\nown = { package = \"rand\", version = \"0.9\" }\n\
                     log.workspace = true\n[target.'cfg(target_os = \"macos\")'.dependencies]\n\
                     libc = \"0.2\"\n[workspace.dependencies]\nregex = \"1\"\n";
        for (path, text, name, found) in [
            (
                "requirements.txt",
                "# ruff\nRuff[x]==1 # why\n",
                "ruff",
                Some("Ruff[x]==1 # why"),
            ),
            ("requirements.txt", "ruff-lsp\n-r ruff.txt\n", "ruff", None),
            (
                "pyproject.toml",
                python,
                "ruff",
                Some("project.dependencies=\"Ruff==0.6.9\""),
            ),
            (
                "pyproject.toml",
                python,
                "import-linter",
                Some("dependency-groups/dev=\"import_linter>=2\""),
            ),
            (
                "pyproject.toml",
                python,
                "attrs",
                Some("tool.poetry.dependencies/attrs=\"^23\""),
            ),
            // The name of a group is not that of a package.
            ("pyproject.toml", python, "mypy", None),
            (
                "package.json",
                node,
                "react",
                Some("dependencies/react=\"^18\""),
            ),
            (
                "package.json",
                node,
                "@a/b",
                Some("devDependencies/@a/b=\"1\""),
            ),
            ("package.json", node, "reac", None),
            (
                "go.mod",
                go,
                "github.com/a/b/cmd/x",
                Some("require github.com/a/b v1.0.0"),
            ),
            ("go.mod", go, "github.com/a/bc", None),
            (
                "Cargo.toml",
                cargo,
                "serde-json",
                Some("dependencies/serde_json=\"1\""),
            ),
            (
                "Cargo.toml",
                cargo,
                "rand",
                Some("dependencies/own={ package = \"rand\", version = \"0.9\" }"),
            ),
            (
                "Cargo.toml",
                cargo,
                "log",
                Some("dependencies/log={ workspace = true }"),
            ),
            (
                "Cargo.toml",
                cargo,
                "libc",
                Some("target/dependencies/libc=\"0.2\""),
            ),
            ("Cargo.toml", cargo, "regex", None),
            ("Cargo.toml", cargo, "own", None),
        ] {
            let said = entry(path, text.as_bytes(), name);
            assert_eq!(said.map(|e| e.text).as_deref(), found, "{path}: {name}");
        }
    }

    fn differs(path: &str, old: &str, new: &str) -> bool {
        let there = |text: &str| (!text.is_empty()).then(|| text.as_bytes().to_vec());
        changed(path, there(old).as_deref(), there(new).as_deref())
    }

    #[test]
    fn only_dependency_entries_and_lock_files_are_the_managers() {
        let node = r#"{"scripts":{"test":"vitest"},"dependencies":{"react":"^18"}}"#;
        let python = "[project]\nname = \"a\"\ndependencies = [\"attrs>=23\"]\n";
        let cargo = "[package]\nname = \"a\"\n[dependencies]\nserde = \"1\"\n";
        let go = "module a\n\ngo 1.21\n\nrequire (\n\tgithub.com/a/b v1.0.0\n)\n";
        for (path, old, new) in [
            ("package.json", node, r#"{"dependencies":{"react":"^19"}}"#),
            ("web/package.json", "", node),
            ("package.json", node, "{ not json"),
            ("package-lock.json", "{}", "{ }"),
            ("web/pnpm-lock.yaml", "", "lockfileVersion: 9\n"),
            ("pyproject.toml", python, "[project]\nname = \"a\"\n"),
            (
                "pyproject.toml",
                python,
                "[project]\ndependencies = [\"attrs>=23\"]\n[tool.uv.sources]\nattrs = { path = \"x\" }\n",
            ),
            ("requirements.txt", "attrs\n", "attrs\npandas\n"),
            ("requirements/dev.txt", "", "pytest\n"),
            (
                "Cargo.toml",
                cargo,
                "[dependencies]\nserde = \"1\"\nrand = \"0.9\"\n",
            ),
            (
                "Cargo.toml",
                cargo,
                "[dependencies]\nserde = \"1\"\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
            ),
            ("go.mod", go, "module a\n\nrequire github.com/a/b v1.1.0\n"),
        ] {
            assert!(differs(path, old, new), "{path}: {new}");
        }
        for (path, old, new) in [
            (
                "package.json",
                node,
                r#"{"scripts":{},"dependencies":{"react":"^18"}}"#,
            ),
            ("package.json", "", r#"{"name":"b","dependencies":{}}"#),
            ("tests/fixtures/package.json", "", node),
            ("src/package.ts", "", node),
            (
                "pyproject.toml",
                python,
                "[project]\nname = \"b\"\nversion = \"2\"\ndependencies = [ \"attrs>=23\" ]\n",
            ),
            ("requirements.txt", "attrs\n", "# why\nattrs  # used by a\n"),
            (
                "Cargo.toml",
                cargo,
                "[package]\nname = \"b\"\n[dependencies]\nserde = \"1\"\nown = { path = \"../own\" }\n",
            ),
            (
                "Cargo.lock",
                "[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n",
                "[[package]]\nname = \"a\"\nversion = \"0.2.0\"\n",
            ),
            (
                "go.mod",
                go,
                "module a\n\ngo 1.21\n\nrequire github.com/a/b v1.0.0 // indirect\n",
            ),
        ] {
            assert!(!differs(path, old, new), "{path}: {new}");
        }
    }
}
