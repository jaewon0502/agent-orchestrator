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
