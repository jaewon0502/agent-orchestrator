//! The guardrails of a project (DESIGN.md §25.3, §27.7 `GuardrailSpec`, §27.10): the fixed
//! templates a new one starts with, the tools an existing one has set up already, and whether a
//! change of their settings lets pass what they stopped before. Nothing is run here.

use std::collections::{BTreeMap, BTreeSet};

use orch_contract::{
    ArtifactForm, Blueprint, Check, CommandSpec, Ecosystem, EnvVar, GuardrailCheck, GuardrailKind,
    GuardrailSpec, GuardrailTool, Milestone, PackageSpec, SkeletonEntry, SkeletonKind, TOP_FOLDER,
};
use serde_json::{Map, Value};

use crate::dependencies::python_name;
use crate::hex::sha256;
use crate::policy::schema::Guardrails;
use crate::stacks::Stack;

/// `GuardrailSpec.origin` of a rule the seed writes, and of one an existing repository has.
pub const SEED: &str = "seed";
pub const DETECTED: &str = "detected";

/// The version of the templates, on the first line of each file of settings they write.
const VERSION: u32 = 1;
/// What that line starts with. The version and a digest of the lines below follow.
const HEAD: &str = "# orch guardrails ";
/// Longest run of one tool, in seconds.
const TOOL_TIMEOUT_S: u64 = 600;

/// A tool whose settings orch knows by their files.
struct Known {
    tool: &'static str,
    /// What it guards. `None` for a tool that is no guardrail, whose switches count all the same.
    guards: Option<(GuardrailKind, &'static str, Stack)>,
    files: &'static [&'static str],
    /// The table it reads in `pyproject.toml`, `package.json` or `Cargo.toml`.
    table: Option<(&'static str, &'static str)>,
}

const KNOWN: [Known; 11] = [
    Known {
        tool: "ruff",
        guards: Some((GuardrailKind::Lint, "py.ruff.lint", Stack::Pytest)),
        files: &["ruff.toml", ".ruff.toml"],
        table: Some(("pyproject.toml", "tool.ruff")),
    },
    Known {
        tool: "mypy",
        guards: Some((GuardrailKind::Typecheck, "py.mypy.typecheck", Stack::Pytest)),
        files: &["mypy.ini", ".mypy.ini"],
        table: Some(("pyproject.toml", "tool.mypy")),
    },
    Known {
        tool: "pyright",
        guards: Some((
            GuardrailKind::Typecheck,
            "py.pyright.typecheck",
            Stack::Pytest,
        )),
        files: &["pyrightconfig.json"],
        table: Some(("pyproject.toml", "tool.pyright")),
    },
    Known {
        tool: "import-linter",
        guards: Some((
            GuardrailKind::ImportBoundary,
            "py.import_linter.boundary",
            Stack::Pytest,
        )),
        files: &[".importlinter"],
        table: Some(("pyproject.toml", "tool.importlinter")),
    },
    Known {
        tool: "eslint",
        guards: Some((GuardrailKind::Lint, "js.eslint.lint", Stack::Vitest)),
        files: &[
            "eslint.config.js",
            "eslint.config.mjs",
            "eslint.config.cjs",
            "eslint.config.ts",
            "eslint.config.mts",
            "eslint.config.cts",
            ".eslintrc",
            ".eslintrc.js",
            ".eslintrc.cjs",
            ".eslintrc.json",
            ".eslintrc.yml",
            ".eslintrc.yaml",
        ],
        table: Some(("package.json", "eslintConfig")),
    },
    Known {
        tool: "tsc",
        guards: Some((GuardrailKind::Typecheck, "ts.typecheck", Stack::Vitest)),
        files: &["tsconfig.json"],
        table: None,
    },
    Known {
        tool: "knip",
        guards: Some((GuardrailKind::Unused, "js.knip.unused", Stack::Vitest)),
        files: &["knip.json", "knip.jsonc"],
        table: Some(("package.json", "knip")),
    },
    Known {
        tool: "golangci-lint",
        guards: Some((GuardrailKind::Lint, "go.golangci.lint", Stack::Go)),
        files: &[
            ".golangci.yml",
            ".golangci.yaml",
            ".golangci.toml",
            ".golangci.json",
        ],
        table: None,
    },
    Known {
        tool: "clippy",
        guards: Some((GuardrailKind::Lint, "rs.clippy.lint", Stack::Cargo)),
        files: &["clippy.toml", ".clippy.toml"],
        table: Some(("Cargo.toml", "lints")),
    },
    Known {
        tool: "flake8",
        guards: None,
        files: &[".flake8"],
        table: None,
    },
    Known {
        tool: "coverage",
        guards: None,
        files: &[".coveragerc"],
        table: Some(("pyproject.toml", "tool.coverage")),
    },
];

/// The files of a repository, by their path from its top.
pub type Read<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

/// A tool a repository has set up, and the file that says so.
pub struct Configured {
    pub tool: &'static str,
    /// Where its settings are: a file, or a table of one (`pyproject.toml#tool.ruff`).
    pub config: String,
    /// For `tsc`: what [`projects`] says.
    projects: Vec<String>,
    guards: Option<(GuardrailKind, &'static str, Stack)>,
}

/// The tools set up at the top of a repository, whose files `read` gives. Only settings are
/// read, and nothing runs.
#[must_use]
pub fn configured(read: Read<'_>) -> Vec<Configured> {
    let mut shared: BTreeMap<&str, Option<Value>> = BTreeMap::new();
    let mut found = Vec::new();
    for known in &KNOWN {
        let file = known.files.iter().find(|f| read(f).is_some());
        let config = file.map(|f| (*f).to_owned()).or_else(|| {
            let (file, table) = known.table?;
            let doc = shared
                .entry(file)
                .or_insert_with(|| settings(file, &read(file)?))
                .as_ref()?;
            at(doc, table).map(|_| format!("{file}#{table}"))
        });
        if let Some(config) = config {
            found.push(Configured {
                tool: known.tool,
                config,
                projects: match known.tool {
                    "tsc" => projects(read),
                    _ => Vec::new(),
                },
                guards: known.guards,
            });
        }
    }
    found
}

/// The settings of the projects that `tsconfig.json` only points to. Such a file has no source of
/// its own, so `tsc` reads nothing by it. Empty when it is a project itself.
#[must_use]
pub fn projects(read: Read<'_>) -> Vec<String> {
    let points_to = |path: &str| -> Vec<String> {
        let doc = read(path).and_then(|data| settings(path, &data));
        let doc = doc.unwrap_or_default();
        if doc["files"] != Value::Array(Vec::new()) || doc.get("include").is_some() {
            return Vec::new();
        }
        let all = doc["references"].as_array().into_iter().flatten();
        all.filter_map(|r| relative(path, r["path"].as_str()?))
            .map(|to| match to.ends_with(".json") {
                true => to,
                false => format!("{to}/tsconfig.json"),
            })
            .collect()
    };
    let mut seen = Vec::new();
    let mut left = points_to("tsconfig.json");
    left.reverse();
    let mut found = Vec::new();
    while let Some(path) = left.pop() {
        if seen.contains(&path) {
            continue;
        }
        let more = points_to(&path);
        if more.is_empty() {
            found.push(path.clone());
        }
        left.extend(more.into_iter().rev());
        seen.push(path);
    }
    found
}

/// The files that the settings in `from` take more settings from, whatever their names are: what
/// they extend, and the projects they point to.
#[must_use]
pub fn taken_in(from: Vec<String>, read: Read<'_>) -> Vec<String> {
    let names = |doc: &Value| -> Vec<String> {
        let one_or_all = |v: &Value| match v {
            Value::Array(all) => all.clone(),
            one => vec![one.clone()],
        };
        let extended = [
            "extends",
            "extend",
            "tool.ruff.extend",
            "tool.pyright.extends",
        ]
        .iter()
        .filter_map(|key| at(doc, key))
        .flat_map(one_or_all);
        let projects = doc["references"].as_array().into_iter().flatten();
        let all = extended.chain(projects.map(|r| r["path"].clone()));
        all.filter_map(|v| v.as_str().map(str::to_owned)).collect()
    };
    let mut seen: BTreeSet<String> = from.iter().cloned().collect();
    let mut left = from;
    let mut found = Vec::new();
    while let Some(path) = left.pop() {
        let Some(doc) = read(&path).and_then(|data| settings(&path, &data)) else {
            continue;
        };
        for to in names(&doc).iter().filter_map(|to| relative(&path, to)) {
            // The end of a name may be left out.
            for file in [format!("{to}.json"), format!("{to}/tsconfig.json"), to] {
                if !seen.contains(&file) && read(&file).is_some() {
                    seen.insert(file.clone());
                    left.push(file.clone());
                    found.push(file);
                }
            }
        }
    }
    found
}

/// Whether the file `path` can say what `tool` is to find. What it finds in such a file itself
/// says nothing on its own of who wrote it: the rule may be as new as the line.
#[must_use]
pub fn steers(tool: &str, path: &str) -> bool {
    const CODE: [&str; 9] = ["py", "js", "cjs", "mjs", "jsx", "ts", "cts", "mts", "tsx"];
    let name = path.rsplit('/').next().unwrap_or(path);
    let code = name
        .rsplit_once('.')
        .is_some_and(|(_, end)| CODE.contains(&end));
    let mut known = KNOWN.iter().filter(|k| k.tool == tool);
    !code || known.any(|k| k.files.contains(&name))
}

/// The path that `to` names in the file `path`. `None` when it leads out of the repository.
fn relative(path: &str, to: &str) -> Option<String> {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    for part in to.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The guardrails an existing repository has, as far as they are for the language of `stack`.
/// One whose findings orch cannot count is listed, and off.
#[must_use]
pub fn detected(found: &[Configured], stack: Stack) -> Vec<GuardrailSpec> {
    found
        .iter()
        .filter_map(|c| {
            let (kind, rule, language) = c.guards?;
            (language.language() == stack.language()).then(|| GuardrailSpec {
                rule_id: rule.to_owned(),
                kind,
                tool: c.tool.to_owned(),
                enabled: command(c.tool).is_some(),
                origin: DETECTED.to_owned(),
                config_paths: std::iter::once(c.config.split('#').next().unwrap_or_default())
                    .chain(c.projects.iter().map(String::as_str))
                    .map(str::to_owned)
                    .collect(),
                warn_until: None,
            })
        })
        .collect()
}

// ------------------------------------------------------------------------------ the templates

/// A rule of the template of a new Python project, with the codes its tool gives what it finds.
struct Template {
    rule: &'static str,
    kind: GuardrailKind,
    tool: &'static str,
    file: &'static str,
    codes: &'static [&'static str],
}

const PYTHON: [Template; 7] = [
    Template {
        rule: "py.ruff.pyflakes",
        kind: GuardrailKind::Lint,
        tool: "ruff",
        file: "ruff.toml",
        codes: &["F"],
    },
    Template {
        rule: "py.ruff.unused",
        kind: GuardrailKind::Unused,
        tool: "ruff",
        file: "ruff.toml",
        codes: &["F401", "F811", "F841"],
    },
    Template {
        rule: "py.ruff.bugbear",
        kind: GuardrailKind::Lint,
        tool: "ruff",
        file: "ruff.toml",
        codes: &["B"],
    },
    Template {
        rule: "py.ruff.forbid_debug",
        kind: GuardrailKind::Lint,
        tool: "ruff",
        file: "ruff.toml",
        codes: &["T10"],
    },
    // Code left in comments, and what is marked as a hack.
    Template {
        rule: "py.ruff.lint",
        kind: GuardrailKind::Lint,
        tool: "ruff",
        file: "ruff.toml",
        codes: &["ERA001", "FIX004"],
    },
    Template {
        rule: "py.mypy.strict",
        kind: GuardrailKind::Typecheck,
        tool: "mypy",
        file: "mypy.ini",
        codes: &[],
    },
    Template {
        rule: "py.import_linter.layers",
        kind: GuardrailKind::ImportBoundary,
        tool: "import-linter",
        file: ".importlinter",
        codes: &[],
    },
];
/// A printed line is what a program with a command line gives, and a leftover in the others.
const PRINT: &str = "T20";

fn prints(form: ArtifactForm) -> bool {
    !matches!(
        form,
        ArtifactForm::WebApp | ArtifactForm::Bot | ArtifactForm::Library
    )
}

/// The rules a new project starts with: all of them on, all off, or for `light` the types of the
/// first milestone only told. A person turns single ones off on screen 1. Empty for a language
/// without a template.
#[must_use]
pub fn seeded(stack: Stack, strength: Guardrails, layered: bool) -> Vec<GuardrailSpec> {
    if stack != Stack::Pytest {
        return Vec::new();
    }
    PYTHON
        .iter()
        .filter(|t| layered || t.kind != GuardrailKind::ImportBoundary)
        .map(|t| GuardrailSpec {
            rule_id: t.rule.to_owned(),
            kind: t.kind,
            tool: t.tool.to_owned(),
            enabled: strength != Guardrails::Off,
            origin: SEED.to_owned(),
            config_paths: vec![t.file.to_owned()],
            warn_until: warns(strength, t.kind),
        })
        .collect()
}

/// How the rules of a new project hold with `strength`, whichever of them are on.
pub fn refit(bp: &mut Blueprint, strength: Guardrails) {
    let mut rules = bp.guardrails.clone();
    for g in rules.iter_mut().filter(|g| g.origin == SEED) {
        g.warn_until = warns(strength, g.kind);
    }
    set(bp, rules);
}

fn warns(strength: Guardrails, kind: GuardrailKind) -> Option<Milestone> {
    (strength == Guardrails::Light && kind == GuardrailKind::Typecheck).then_some(Milestone::M2)
}

/// Give a design these rules, with the checks and the packages that go with them in the place of
/// those of the rules it had. A package that the design names for itself stays as it is, and is
/// the tool of its rules too.
pub fn set(bp: &mut Blueprint, rules: Vec<GuardrailSpec>) {
    let named = &mut bp.contracts.environment.packages;
    named.retain(|p| !is_tool(p));
    for package in packages(&rules) {
        let same = |p: &PackageSpec| {
            (p.ecosystem, &p.cwd) == (package.ecosystem, &package.cwd)
                && python_name(&p.name) == python_name(&package.name)
        };
        if !named.iter().any(same) {
            named.push(package);
        }
    }
    let all = &mut bp.contracts.verification.checks;
    all.retain(|c| !matches!(c, Check::GuardrailCheck(_)));
    all.extend(checks(&rules));
    bp.guardrails = rules;
}

/// Turn one rule of a new project on or off. `false` when it has no such rule: what an existing
/// repository has set up is not the screen's to change (§25.2).
pub fn switch(bp: &mut Blueprint, rule: &str, on: bool) -> bool {
    let mut rules = bp.guardrails.clone();
    let mut mine = rules.iter_mut();
    let Some(g) = mine.find(|g| g.origin == SEED && g.rule_id == rule) else {
        return false;
    };
    g.enabled = on;
    set(bp, rules);
    true
}

/// The layers a design names, from the outside in, as far as its first folders are in one. Fewer
/// than two bound nothing.
#[must_use]
pub fn layers(named: &[String], skeleton: &[SkeletonEntry]) -> Vec<String> {
    let used = |name: &&String| {
        skeleton
            .iter()
            .any(|e| e.layer.as_ref() == Some(name) && module(e).is_some())
    };
    let mut found: Vec<String> = Vec::new();
    for name in named.iter().filter(used) {
        if !found.contains(name) {
            found.push(name.clone());
        }
    }
    if found.len() < 2 {
        found.clear();
    }
    found
}

/// The Python module of a folder of the design, below `src` or at the top.
fn module(e: &SkeletonEntry) -> Option<String> {
    let path = e.path.strip_prefix("src/").unwrap_or(&e.path);
    let named = |part: &str| {
        !part.starts_with(|c: char| c.is_ascii_digit())
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    (e.kind == SkeletonKind::Dir && path != "src" && path.split('/').all(named))
        .then(|| path.replace('/', "."))
}

/// The files the seed writes for the rules of `bp` that are on: the settings of their tools, and
/// what makes packages of the folders that have layers.
#[must_use]
pub fn files(bp: &Blueprint) -> Vec<(String, String)> {
    let on = |t: &&Template| {
        bp.guardrails
            .iter()
            .any(|g| g.enabled && g.origin == SEED && g.rule_id == t.rule)
    };
    let rules: Vec<&Template> = PYTHON.iter().filter(on).collect();
    let uses = |tool: &str| rules.iter().any(|t| t.tool == tool);
    let mut out = Vec::new();
    if uses("ruff") {
        let mut select: Vec<&str> = rules.iter().flat_map(|t| t.codes).copied().collect();
        if select.contains(&"T10") && !prints(bp.form) {
            select.push(PRINT);
        }
        let has = |rule: &str| rules.iter().any(|t| t.rule == rule);
        let quoted = |codes: &[&str]| {
            let codes: Vec<_> = codes.iter().map(|c| format!("\"{c}\"")).collect();
            codes.join(", ")
        };
        let mut text = format!("[lint]\nselect = [{}]\n", quoted(&select));
        // The codes of a rule that is off are part of a wider one that is on.
        if has("py.ruff.pyflakes") && !has("py.ruff.unused") {
            text.push_str(&format!("ignore = [{}]\n", quoted(PYTHON[1].codes)));
        }
        out.push(("ruff.toml".to_owned(), signed(&text)));
    }
    if uses("mypy") {
        // A test comes before the code it names, and may not have types of its own. What comes
        // from a package without types is `Any`, which a class may extend and a decorator be.
        out.push((
            "mypy.ini".to_owned(),
            signed(
                "[mypy]\nstrict = True\nignore_missing_imports = True\n\
                 disallow_subclassing_any = False\ndisallow_untyped_decorators = False\n\
                 mypy_path = src\n\
                 explicit_package_bases = True\n\
                 exclude = (^|/)(tests?/|test_[^/]*\\.py$|[^/]*_test\\.py$|conftest\\.py$)\n",
            ),
        ));
    }
    if uses("import-linter") {
        let folders = |layer: &String| -> Vec<String> {
            let of_layer = bp
                .skeleton
                .iter()
                .filter(|e| e.layer.as_ref() == Some(layer));
            of_layer.filter_map(module).collect()
        };
        let layers: Vec<Vec<String>> = bp.layers.iter().map(folders).collect();
        let mut roots: Vec<&str> = layers
            .iter()
            .flatten()
            .filter_map(|m| m.split('.').next())
            .collect();
        roots.sort_unstable();
        roots.dedup();
        let mut text = "[importlinter]\nroot_packages =\n".to_owned();
        for root in &roots {
            text.push_str(&format!("    {root}\n"));
        }
        text.push_str("\n[importlinter:contract:layers]\nname = Layers\ntype = layers\nlayers =\n");
        for modules in &layers {
            text.push_str(&format!("    {}\n", modules.join(" : ")));
        }
        out.push((".importlinter".to_owned(), signed(&text)));
        out.extend(packages_of(bp));
    }
    out
}

/// `text` below the line that says what wrote it.
fn signed(text: &str) -> String {
    let digest = sha256(text);
    format!("{HEAD}{VERSION} {digest}\n{text}")
}

/// Whether `text` is a file of settings as a template wrote it. One that a person changed since
/// is theirs.
#[must_use]
pub fn is_own(text: &str) -> bool {
    let signed = text.strip_prefix(HEAD).and_then(|t| t.split_once('\n'));
    signed.is_some_and(|(line, rest)| {
        let digest = line.split_once(' ').map(|(_, digest)| digest);
        digest == Some(sha256(rest).as_str())
    })
}

/// The files of settings the templates may write.
pub fn setting_files() -> impl Iterator<Item = &'static str> {
    let files: BTreeSet<_> = PYTHON.iter().map(|t| t.file).collect();
    files.into_iter()
}

/// `__init__.py` of every folder that has a layer, and of those around it.
fn packages_of(bp: &Blueprint) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for e in bp.skeleton.iter().filter(|e| e.layer.is_some()) {
        if module(e).is_none() {
            continue;
        }
        let mut dir = e.path.as_str();
        while !matches!(dir, "" | "src") {
            found.insert(format!("{dir}/__init__.py"), String::new());
            dir = dir.rsplit_once('/').map_or("", |(up, _)| up);
        }
    }
    found
}

/// `PackageSpec.approved_by` of the tool of a rule. What a design names for itself has the
/// person's yes to the design.
const BY_RULE: &str = "auto_rule";

/// Whether `package` is in a design only as the tool of its rules.
#[must_use]
pub fn is_tool(package: &PackageSpec) -> bool {
    package.source == "blueprint" && package.approved_by == BY_RULE
}

/// The tools of the rules that are on, as packages of the project: the checks and the workers
/// then have the same (§27.9).
#[must_use]
pub fn packages(rules: &[GuardrailSpec]) -> Vec<PackageSpec> {
    ["ruff", "mypy", "import-linter"]
        .into_iter()
        .filter(|tool| {
            rules
                .iter()
                .any(|g| g.enabled && g.origin == SEED && g.tool == *tool)
        })
        .map(|tool| PackageSpec {
            ecosystem: Ecosystem::Pypi,
            name: tool.to_owned(),
            version_spec: None,
            source: "blueprint".to_owned(),
            approved_by: BY_RULE.to_owned(),
            request_id: None,
            cwd: TOP_FOLDER.to_owned(),
        })
        .collect()
}

/// The tools of the rules that are on, as the profile of a repository names them (§27.10).
#[must_use]
pub fn tools(rules: &[GuardrailSpec]) -> Vec<Value> {
    let mut found: Vec<GuardrailTool> = Vec::new();
    for g in rules.iter().filter(|g| g.enabled) {
        if !found.iter().any(|t| (t.kind, &t.tool) == (g.kind, &g.tool)) {
            found.push(GuardrailTool {
                kind: g.kind,
                tool: g.tool.clone(),
                config: g.config_paths.first().cloned().unwrap_or_default(),
                strict: (g.kind == GuardrailKind::Typecheck && g.origin == SEED).then_some(true),
            });
        }
    }
    found.iter().map(|t| serde_json::json!(t)).collect()
}

/// The kinds of guardrail that an existing repository has not set up.
#[must_use]
pub fn gaps(rules: &[GuardrailSpec]) -> Vec<Value> {
    if rules.iter().any(|g| g.origin == SEED) {
        return Vec::new();
    }
    let kinds = [
        GuardrailKind::Lint,
        GuardrailKind::Typecheck,
        GuardrailKind::ImportBoundary,
    ];
    kinds
        .iter()
        .filter(|k| !rules.iter().any(|g| g.kind == **k))
        .map(|k| k.as_str().into())
        .collect()
}

/// Whether these are the rules of a repository that was there before orch: they hold back what
/// gets worse, since it may not be clean.
#[must_use]
pub fn ratcheted(rules: &[GuardrailSpec]) -> bool {
    rules.iter().any(|g| g.origin == DETECTED)
}

/// The name of a tool a template uses.
#[must_use]
pub fn tool_name(tool: &str) -> &'static str {
    KNOWN
        .iter()
        .find(|k| k.tool == tool)
        .map_or("package", |k| k.tool)
}

/// What a person types to run `tool`, without what only makes its answer easier to read.
fn command(tool: &str) -> Option<&'static [&'static str]> {
    Some(match tool {
        "ruff" => &["ruff", "check", "--no-cache", "."],
        "mypy" => &["mypy", "--cache-dir=/dev/null", "."],
        "pyright" => &["pyright"],
        "import-linter" => &["lint-imports", "--no-cache"],
        "eslint" => &["eslint", "."],
        "tsc" => &["tsc", "--noEmit"],
        _ => return None,
    })
}

/// One check for each tool and kind of the rules that are on (§27.8 `GuardrailCheck`).
#[must_use]
pub fn checks(rules: &[GuardrailSpec]) -> Vec<Check> {
    let mut found: Vec<GuardrailCheck> = Vec::new();
    for g in rules.iter().filter(|g| g.enabled) {
        let same = |c: &&mut GuardrailCheck| {
            (c.guardrail_kind, &c.tool, c.warn_until) == (g.kind, &g.tool, g.warn_until)
        };
        if let Some(check) = found.iter_mut().find(same) {
            check.rules.push(g.rule_id.clone());
            continue;
        }
        let Some(argv) = command(&g.tool) else {
            continue;
        };
        found.push(GuardrailCheck {
            check_id: format!("{}-{}", g.kind.as_str().replace('_', "-"), g.tool),
            guardrail_kind: g.kind,
            tool: g.tool.clone(),
            command: CommandSpec {
                argv: argv.iter().map(|a| (*a).to_owned()).collect(),
                cwd: ".".to_owned(),
                // It finds the packages as the tests do.
                env: if g.kind == GuardrailKind::ImportBoundary {
                    vec![EnvVar {
                        name: "PYTHONPATH".to_owned(),
                        value: "src:.".to_owned(),
                    }]
                } else {
                    Vec::new()
                },
                timeout_s: TOOL_TIMEOUT_S,
                display: match (g.tool.as_str(), &g.config_paths[..]) {
                    ("tsc", [_, projects @ ..]) if !projects.is_empty() => {
                        let each = projects.iter();
                        let each = each.map(|p| format!("{} -p {p}", argv.join(" ")));
                        each.collect::<Vec<_>>().join("; ")
                    }
                    _ => argv.join(" "),
                },
            },
            rules: vec![g.rule_id.clone()],
            warn_until: g.warn_until,
        });
    }
    found.into_iter().map(Check::GuardrailCheck).collect()
}

/// Which of `rules` the finding `code` of `tool` breaks: the one that names it most exactly.
/// `None` when it is one of another check's rules.
#[must_use]
pub fn rule_of<'a>(rules: &'a [String], tool: &str, code: &str) -> Option<&'a String> {
    let named = |t: &Template| {
        let codes = t.codes.iter().copied();
        let codes = codes.chain((t.rule == "py.ruff.forbid_debug").then_some(PRINT));
        codes
            .filter(|c| code.starts_with(c))
            .map(str::len)
            .max()
            .map(|len| (len, t.rule))
    };
    let known = PYTHON.iter().filter(|t| t.tool == tool);
    match known.filter_map(named).max() {
        Some((_, rule)) if rules.iter().any(|r| is_template(r) && r != "py.ruff.lint") => {
            rules.iter().find(|r| *r == rule)
        }
        _ => rules.first(),
    }
}

fn is_template(rule: &str) -> bool {
    PYTHON.iter().any(|t| t.rule == rule)
}

// ------------------------------------------------------------------------- changes of settings

/// The tables of a manifest that several programs read, which say how strict the guardrails are.
/// `None` when it cannot be read.
fn tables(path: &str, data: Option<&[u8]>) -> Option<BTreeMap<&'static str, Value>> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(data) = data else {
        return Some(BTreeMap::new());
    };
    let doc = settings(name, data)?;
    let tables = KNOWN
        .iter()
        .filter(|k| k.tool != "coverage")
        .filter_map(|k| k.table)
        .chain([("Cargo.toml", "workspace.lints")])
        .filter(|(file, _)| *file == name);
    Some(
        tables
            .filter_map(|(_, table)| Some((table, at(&doc, table)?.clone())))
            .collect(),
    )
}

/// Whether `path` is a manifest that several programs read, a guardrail's among them.
#[must_use]
pub fn shared(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let mut tables = KNOWN.iter().filter_map(|k| k.table);
    tables.any(|(file, _)| file == name)
}

/// Whether a change of a shared manifest touches the settings of a guardrail that was there
/// (§30 X30). A tool that is set up for the first time takes nothing away.
#[must_use]
pub fn changed(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> bool {
    if old == new {
        return false;
    }
    match (tables(path, old), tables(path, new)) {
        (Some(old), Some(new)) => old.iter().any(|(table, was)| new.get(table) != Some(was)),
        // Without the old one nothing says that there was a guardrail.
        (Some(old), None) => !old.is_empty(),
        (None, _) => false,
    }
}

/// The tools that go by the settings closest to a file.
const CLOSEST: [&str; 2] = ["ruff", "eslint"];

/// The tool among `found` that the file `path` now has settings for and had none: they hold for
/// the code beside them in the place of those the repository has.
#[must_use]
pub fn set_apart(
    found: &[Configured],
    path: &str,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
) -> Option<&'static str> {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let sets = |known: &Known, data: Option<&[u8]>| {
        // At the top a file of the tool's own comes before a table.
        let table = known
            .table
            .filter(|(file, _)| *file == name && !folder.is_empty());
        let has = |table| Some(at(&settings(name, data?)?, table)?.clone());
        data.is_some() && known.files.contains(&name)
            || table.and_then(|(_, table)| has(table)).is_some()
    };
    KNOWN
        .iter()
        .filter(|k| CLOSEST.contains(&k.tool) && found.iter().any(|c| c.tool == k.tool))
        .find(|k| sets(k, new) && !sets(k, old))
        .map(|k| k.tool)
}

/// The settings of the file `path` as one value, by its name. `None` for a format that is not
/// read here, or a text that does not parse.
fn settings(path: &str, data: &[u8]) -> Option<Value> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let text = std::str::from_utf8(data).ok()?;
    if name.ends_with(".toml") {
        return serde_json::to_value(toml::from_str::<toml::Table>(text).ok()?).ok();
    }
    if name.ends_with(".json") || name.ends_with(".jsonc") || name == ".eslintrc" {
        return serde_json::from_str(text)
            .ok()
            .or_else(|| serde_json::from_str(&plain_json(text)).ok());
    }
    let ini = [
        "mypy.ini",
        ".mypy.ini",
        ".importlinter",
        ".flake8",
        ".coveragerc",
        "setup.cfg",
        "tox.ini",
        "pytest.ini",
    ];
    ini.contains(&name).then(|| ini_value(text))
}

/// JSON without the comments and the last commas that tools allow in it.
fn plain_json(text: &str) -> String {
    let (mut out, mut chars) = (String::new(), text.chars().peekable());
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                out.push(c);
                out.extend(chars.next());
                continue;
            }
            '"' => quoted = !quoted,
            '/' if !quoted && chars.peek() == Some(&'/') => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
                continue;
            }
            '/' if !quoted && chars.peek() == Some(&'*') => {
                let mut before = ' ';
                for c in chars.by_ref().skip(1) {
                    if before == '*' && c == '/' {
                        break;
                    }
                    before = c;
                }
                continue;
            }
            '}' | ']' if !quoted => {
                let kept = out.trim_end().trim_end_matches(',').len();
                out.truncate(kept);
            }
            _ => {}
        }
        out.push(c);
    }
    out
}

/// The sections of an INI file. A value of several lines, or with commas, is a list.
fn ini_value(text: &str) -> Value {
    let mut sections: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut section = String::new();
    for line in text.lines() {
        let bare = line.trim();
        if bare.is_empty() || bare.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = bare.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            name.trim().clone_into(&mut section);
            continue;
        }
        let keys = sections.entry(section.clone()).or_default();
        match line.split_once(['=', ':']) {
            Some((key, value)) if !line.starts_with(char::is_whitespace) => {
                keys.push((key.trim().to_ascii_lowercase(), value.trim().to_owned()));
            }
            _ => {
                if let Some((_, value)) = keys.last_mut() {
                    value.push('\n');
                    value.push_str(bare);
                }
            }
        }
    }
    let value = |text: String| match text.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Value::Bool(true),
        "false" | "no" | "off" => Value::Bool(false),
        _ if text.contains(['\n', ',']) => text
            .split(['\n', ','])
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect(),
        _ => text
            .parse::<f64>()
            .map_or_else(|_| Value::String(text.clone()), Value::from),
    };
    let sections = sections.into_iter().map(|(name, keys)| {
        let keys = keys.into_iter().map(|(k, v)| (k, value(v)));
        (name, Value::Object(keys.collect::<Map<_, _>>()))
    });
    Value::Object(sections.collect())
}

fn at<'a>(doc: &'a Value, table: &str) -> Option<&'a Value> {
    table.split('.').try_fold(doc, |v, key| v.get(key))
}

/// The keys of `tsconfig.json` that decide what the compiler stops at. The others say how it
/// builds, which any card may change.
fn checks_types(key: &str) -> bool {
    key.starts_with("strict")
        || matches!(
            key,
            "alwaysStrict"
                | "checkJs"
                | "exactOptionalPropertyTypes"
                | "noFallthroughCasesInSwitch"
                | "noImplicitAny"
                | "noImplicitOverride"
                | "noImplicitReturns"
                | "noImplicitThis"
                | "noPropertyAccessFromIndexSignature"
                | "noUncheckedIndexedAccess"
                | "noUnusedLocals"
                | "noUnusedParameters"
                | "useUnknownInCatchVariables"
        )
}

/// How many files `tsconfig.json` may extend, one by the other.
const EXTENDS_MAX: usize = 10;

/// The keys of the file `path` that decide what the compiler stops at, with those of the files it
/// extends, and whether one of these is not in the repository.
fn type_options(path: &str, read: Read<'_>, depth: usize) -> Option<(Map<String, Value>, bool)> {
    let doc = settings(path, &read(path)?)?;
    let bases = match &doc["extends"] {
        Value::Array(all) => all.iter().filter_map(Value::as_str).collect(),
        one => Vec::from_iter(one.as_str()),
    };
    let (mut all, mut unread) = (Map::new(), false);
    for base in bases {
        let file = base.starts_with('.').then(|| relative(path, base));
        let found = file.flatten().filter(|_| depth > 0).and_then(|file| {
            let mut names = [file.clone(), format!("{file}.json")].into_iter();
            names.find_map(|file| type_options(&file, read, depth - 1))
        });
        let (options, more) = found.unwrap_or((Map::new(), true));
        all.extend(options);
        unread |= more;
    }
    let own = doc["compilerOptions"].as_object().into_iter().flatten();
    let own = own.filter(|(key, _)| checks_types(key));
    all.extend(own.map(|(key, value)| (key.clone(), value.clone())));
    Some((all, unread))
}

/// A setting that lets pass what it stopped before.
#[derive(Debug, PartialEq, Eq)]
pub struct Loosened {
    /// Its last key.
    pub key: String,
    /// `false` when a file outside the repository may still set it.
    pub sure: bool,
}

/// The first setting of the file `path` that is looser in `new` than in `old`. `None` when there
/// is none, and for a file whose settings are not read here.
#[must_use]
pub fn loosened(path: &str, old: Read<'_>, new: Read<'_>) -> Option<Loosened> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let mut found = Vec::new();
    if name.starts_with("tsconfig") {
        let (old, _) = type_options(path, old, EXTENDS_MAX)?;
        let (new, unread) = match new(path) {
            Some(_) => type_options(path, new, EXTENDS_MAX)?,
            None => (Map::new(), false),
        };
        let sure = |key: &String| !unread || new.contains_key(key);
        compare(
            "",
            "",
            &Value::Object(old),
            &Value::Object(new.clone()),
            &mut found,
        );
        let at = found.iter().position(sure).unwrap_or(0);
        let key = found.into_iter().nth(at)?;
        return Some(Loosened {
            sure: sure(&key),
            key,
        });
    }
    let shared = KNOWN.iter().filter_map(|k| k.table);
    let shared = shared.chain([
        ("Cargo.toml", "workspace.lints"),
        ("pyproject.toml", "tool.pytest"),
        ("package.json", "jest"),
    ]);
    let mine: Vec<_> = shared.filter(|(file, _)| *file == name).collect();
    let own = KNOWN.iter().flat_map(|k| k.files);
    let mut own = own.chain(["setup.cfg", "tox.ini", "pytest.ini"].iter());
    if mine.is_empty() && !own.any(|f| *f == name) {
        return None;
    }
    let tables = |data: &[u8]| -> Option<Value> {
        let doc = settings(name, data)?;
        if mine.is_empty() {
            return Some(doc);
        }
        let mine = mine
            .iter()
            .filter_map(|(_, table)| Some(((*table).to_owned(), at(&doc, table)?.clone())));
        Some(Value::Object(mine.collect()))
    };
    let old = tables(&old(path)?)?;
    let new = new(path).map_or(Some(Value::Null), |data| tables(&data))?;
    compare("", "", &old, &new, &mut found);
    let key = found.into_iter().next()?;
    Some(Loosened { key, sure: true })
}

/// How much a word lets pass: the lower, the more.
fn severity(v: &Value) -> Option<u8> {
    Some(match v {
        Value::Number(n) => u8::try_from(n.as_u64()?).ok().filter(|n| *n <= 2)? * 2,
        Value::Array(a) => return severity(a.first()?),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "off" | "none" | "allow" => 0,
            "information" => 1,
            "basic" | "warn" | "warning" => 2,
            "standard" => 3,
            "strict" | "error" | "deny" | "forbid" => 4,
            _ => return None,
        },
        _ => return None,
    })
}

/// `key` is the last one of `path`.
fn compare(path: &str, key: &str, old: &Value, new: &Value, found: &mut Vec<String>) {
    const NONE: &Value = &Value::Null;
    let lower = path.to_ascii_lowercase();
    // `warn_unused_ignores` and `disallow_any_expr` name what they ask for.
    let asks = ["warn", "disallow", "report", "no-", "no_"]
        .iter()
        .any(|w| key.starts_with(w));
    let lets = !asks
        && ["ignore", "exclude", "disable", "omit", "skip", "allow"]
            .iter()
            .any(|w| lower.contains(w));
    let loosens = match (old, new) {
        (Value::Object(_), _) | (_, Value::Object(_)) => {
            let keys = |v: &Value| -> Vec<String> {
                v.as_object()
                    .into_iter()
                    .flat_map(Map::keys)
                    .cloned()
                    .collect()
            };
            let mut all = keys(old);
            all.extend(keys(new).into_iter().filter(|k| old.get(k).is_none()));
            for k in all {
                let below = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                let side = |v: &Value| v.get(&k).cloned().unwrap_or_default();
                compare(&below, &k, &side(old), &side(new), found);
            }
            false
        }
        _ if lower.contains("rules") && severity(old).is_some() => {
            severity(new).unwrap_or(0) < severity(old).unwrap_or(0)
        }
        (Value::Array(_), _) | (_, Value::Array(_)) => {
            let items = |v: &Value| v.as_array().cloned().unwrap_or_default();
            let (old, new) = (items(old), items(new));
            if lets {
                new.iter().any(|i| !old.contains(i))
            } else {
                old.iter().any(|i| !new.contains(i))
            }
        }
        (Value::Bool(_), _) | (_, Value::Bool(_)) => {
            let on = |v: &Value| v == &Value::Bool(true);
            if lets {
                on(new) && !on(old)
            } else {
                on(old) && !on(new)
            }
        }
        (Value::Number(_), _) => {
            let number = |v: &Value| v.as_f64();
            let most = ["max", "length", "limit"].iter().any(|w| lower.contains(w));
            let least = ["min", "fail_under", "threshold", "branches", "lines"];
            let least = least.iter().any(|w| lower.contains(w)) || lower.contains("coverage");
            match (number(old), number(new)) {
                (Some(old), Some(new)) => (most && new > old) || (!most && least && new < old),
                _ => (most || least) && new == NONE,
            }
        }
        (Value::String(_), _) => match (severity(old), severity(new)) {
            (Some(old), Some(new)) => new < old,
            _ => lets && new != NONE && old != new,
        },
        (Value::Null, _) => lets && new != NONE,
    };
    if loosens {
        found.push(key.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loosens(path: &str, old: &str, new: &str) -> Option<String> {
        let found = loosened(path, &files(&[(path, old)]), &files(&[(path, new)]))?;
        assert!(found.sure);
        Some(found.key)
    }

    fn files<'a>(all: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<Vec<u8>> + 'a {
        |name| {
            let found = all.iter().find(|(file, _)| *file == name);
            found.map(|(_, text)| text.as_bytes().to_vec())
        }
    }

    #[test]
    fn a_setting_that_lets_more_pass_is_named_and_a_stricter_one_is_not() {
        let ruff = "[lint]\nselect = [\"F\", \"B\"]\nignore = [\"B008\"]\n\
                    [lint.mccabe]\nmax-complexity = 10\n";
        for (new, key) in [
            (ruff.replace(", \"B\"", ""), Some("select")),
            (
                ruff.replace("\"B008\"", "\"B008\", \"F401\""),
                Some("ignore"),
            ),
            (ruff.replace("= 10", "= 30"), Some("max-complexity")),
            (ruff.replace("\"B\"", "\"B\", \"E\""), None),
            (ruff.replace("\"B008\"", ""), None),
            (ruff.replace("= 10", "= 5"), None),
            (
                format!("{ruff}[lint.per-file-ignores]\n\"src/a.py\" = [\"F\"]\n"),
                Some("src/a.py"),
            ),
        ] {
            assert_eq!(loosens("ruff.toml", ruff, &new).as_deref(), key, "{new}");
        }

        let pyproject = |rest: &str| format!("[project]\nname = \"a\"\n{rest}");
        let mypy = pyproject("[tool.mypy]\nstrict = true\nwarn_unused_ignores = false\n");
        for (rest, key) in [
            ("[tool.mypy]\nstrict = false\n", Some("strict")),
            ("", Some("strict")),
            (
                "[tool.mypy]\nstrict = true\nignore_errors = true\n",
                Some("ignore_errors"),
            ),
            (
                "[tool.mypy]\nstrict = true\nwarn_unused_ignores = true\n",
                None,
            ),
        ] {
            let new = pyproject(rest);
            assert_eq!(
                loosens("pyproject.toml", &mypy, &new).as_deref(),
                key,
                "{rest}"
            );
        }
        let cover = |n: u32| pyproject(&format!("[tool.coverage.report]\nfail_under = {n}\n"));
        assert!(loosens("pyproject.toml", &cover(80), &cover(60)).is_some());
        assert!(loosens("pyproject.toml", &cover(60), &cover(80)).is_none());

        let ini = "[mypy]\nstrict = True\n";
        let excused = format!("{ini}[mypy-app.*]\nignore_errors = True\n");
        assert!(loosens("mypy.ini", ini, &excused).is_some());
        assert!(loosens("mypy.ini", ini, "[mypy]\n").is_some());
        // The file itself went away.
        assert!(loosened("mypy.ini", &files(&[("mypy.ini", ini)]), &files(&[])).is_some());

        let eslint = r#"{"rules": {"no-eval": "error", "eqeqeq": ["error", "always"]}}"#;
        let off = eslint.replace("\"error\", \"al", "\"off\", \"al");
        assert_eq!(
            loosens(".eslintrc.json", eslint, &off).as_deref(),
            Some("eqeqeq")
        );
    }

    #[test]
    fn a_tsconfig_is_free_to_change_how_it_builds() {
        let old = "{\n  // strict from the start\n  \"compilerOptions\": {\"strict\": true, \
                   \"target\": \"es2020\", \"skipLibCheck\": false},\n}";
        let built = old.replace("es2020", "es2022").replace("false", "true");
        assert_eq!(loosens("web/tsconfig.json", old, &built), None);
        let loose = old.replace("\"strict\": true", "\"strict\": false");
        assert_eq!(
            loosens("web/tsconfig.json", old, &loose).as_deref(),
            Some("strict")
        );
        assert_eq!(
            loosens("web/tsconfig.json", old, "{}").as_deref(),
            Some("strict")
        );
    }

    #[test]
    fn a_tsconfig_has_the_settings_of_the_files_it_extends() {
        const AT: &str = "web/tsconfig.json";
        let strict = r#"{"compilerOptions": {"strict": true}}"#;
        let base = r#"{"extends": "../base"}"#;
        let key = |old: &[(&str, &str)], new: &[(&str, &str)]| {
            loosened(AT, &files(old), &files(new)).map(|l| (l.key, l.sure))
        };
        let old = [(AT, strict)];
        assert_eq!(key(&old, &[(AT, base), ("base.json", strict)]), None);
        let loose = Some(("strict".to_owned(), true));
        assert_eq!(key(&old, &[(AT, base), ("base.json", "{}")]), loose);
        // What a package says is not in the repository.
        let package = r#"{"extends": "@tsconfig/node20/tsconfig.json"}"#;
        assert_eq!(
            key(&old, &[(AT, package)]),
            Some(("strict".to_owned(), false))
        );
        let off = r#"{"extends": "@tsconfig/node20/tsconfig.json", "compilerOptions": {"strict": false}}"#;
        assert_eq!(key(&old, &[(AT, off)]), loose);
        // Two that extend each other end too.
        let round = [
            (AT, base),
            ("base.json", r#"{"extends": "./web/tsconfig"}"#),
        ];
        assert_eq!(key(&round, &round), None);
    }

    #[test]
    fn a_tsconfig_that_only_points_to_projects_is_checked_by_each_of_them() {
        let all = [
            (
                "tsconfig.json",
                r#"{"files": [], "references": [{"path": "./tsconfig.app.json"}, {"path": "packages"}]}"#,
            ),
            (
                "packages/tsconfig.json",
                r#"{"files": [], "references": [{"path": "ui"}, {"path": "../tsconfig.app.json"}]}"#,
            ),
            ("tsconfig.app.json", r#"{"include": ["src"]}"#),
        ];
        let read = files(&all);
        assert_eq!(
            projects(&read),
            ["tsconfig.app.json", "packages/ui/tsconfig.json"]
        );
        let rules = detected(&configured(&read), Stack::Vitest);
        let found = checks(&rules);
        let Some(Check::GuardrailCheck(check)) = found.first() else {
            panic!("no check");
        };
        assert_eq!(
            check.command.display,
            "tsc --noEmit -p tsconfig.app.json; tsc --noEmit -p packages/ui/tsconfig.json"
        );
        // One with sources of its own is a project.
        let own = r#"{"include": ["src"], "references": [{"path": "./tsconfig.node.json"}]}"#;
        assert!(projects(&files(&[("tsconfig.json", own)])).is_empty());
    }

    fn designed() -> Blueprint {
        let text = include_str!("../../orch-mock/scenarios/s1_web.json");
        let doc: Value = serde_json::from_str(text).unwrap();
        let steps = doc["script"].as_array().unwrap();
        let stored = steps
            .iter()
            .find_map(|s| s["event"]["session"].get("blueprint"));
        serde_json::from_value(stored.unwrap().clone()).unwrap()
    }

    fn named(bp: &Blueprint) -> Vec<(&str, Option<&str>)> {
        let packages = bp.contracts.environment.packages.iter();
        packages
            .map(|p| (p.name.as_str(), p.version_spec.as_deref()))
            .collect()
    }

    fn asked(name: &str, versions: Option<&str>) -> PackageSpec {
        PackageSpec {
            ecosystem: Ecosystem::Pypi,
            name: name.to_owned(),
            version_spec: versions.map(str::to_owned),
            source: "blueprint".to_owned(),
            approved_by: "blueprint_confirm".to_owned(),
            request_id: None,
            cwd: TOP_FOLDER.to_owned(),
        }
    }

    #[test]
    fn a_tool_the_design_names_in_any_spelling_is_not_added_again() {
        let mut bp = designed();
        bp.contracts.environment.packages = vec![
            asked("import_linter", Some(">=2,<3")),
            asked("Ruff", Some("==0.6.9")),
            asked("mypy[faster-cache]", None),
        ];
        set(&mut bp, seeded(Stack::Pytest, Guardrails::Strict, true));
        assert_eq!(
            named(&bp),
            [
                ("import_linter", Some(">=2,<3")),
                ("Ruff", Some("==0.6.9")),
                ("mypy[faster-cache]", None),
            ]
        );
    }

    #[test]
    fn a_package_somebody_named_stays_when_the_rules_of_the_tool_go() {
        let mut bp = designed();
        bp.contracts.environment.packages = vec![asked("mypy", None)];
        set(&mut bp, seeded(Stack::Pytest, Guardrails::Strict, false));
        assert_eq!(named(&bp), [("mypy", None), ("ruff", None)]);
        for on in [false, true, false] {
            assert!(switch(&mut bp, "py.mypy.strict", on));
            assert_eq!(named(&bp)[0], ("mypy", None), "{on}");
            assert_eq!(named(&bp).len(), 2, "{on}");
        }
    }

    #[test]
    fn a_package_without_types_may_be_extended_and_decorate() {
        let mut bp = designed();
        set(&mut bp, seeded(Stack::Pytest, Guardrails::Strict, false));
        let all = super::files(&bp);
        let (_, mypy) = all.iter().find(|(name, _)| name == "mypy.ini").unwrap();
        for line in [
            "strict = True",
            "disallow_subclassing_any = False",
            "disallow_untyped_decorators = False",
        ] {
            assert!(mypy.lines().any(|l| l == line), "{mypy}");
        }
    }

    #[test]
    fn the_settings_of_a_repository_name_its_tools_and_only_those_that_count_are_on() {
        let files = [
            (
                "pyproject.toml",
                "[tool.ruff]\nline-length = 100\n[tool.black]\n",
            ),
            (".importlinter", "[importlinter]\nroot_package = app\n"),
            ("tsconfig.json", "{}"),
            ("clippy.toml", ""),
        ];
        let read = |name: &str| {
            let found = files.iter().find(|(file, _)| *file == name);
            found.map(|(_, text)| text.as_bytes().to_vec())
        };
        let found = configured(&read);
        let names: Vec<_> = found.iter().map(|c| (c.tool, c.config.as_str())).collect();
        assert_eq!(
            names,
            [
                ("ruff", "pyproject.toml#tool.ruff"),
                ("import-linter", ".importlinter"),
                ("tsc", "tsconfig.json"),
                ("clippy", "clippy.toml"),
            ]
        );
        let rules = |stack| -> Vec<_> {
            let rules = detected(&found, stack);
            rules.into_iter().map(|g| (g.rule_id, g.enabled)).collect()
        };
        assert_eq!(
            rules(Stack::Pytest),
            [
                ("py.ruff.lint".to_owned(), true),
                ("py.import_linter.boundary".to_owned(), true)
            ]
        );
        assert_eq!(rules(Stack::Jest), [("ts.typecheck".to_owned(), true)]);
        // orch cannot count what clippy finds, and says so by the rule that is off.
        assert_eq!(rules(Stack::Cargo), [("rs.clippy.lint".to_owned(), false)]);
    }

    #[test]
    fn a_finding_belongs_to_the_rule_that_names_it_most_exactly() {
        let rules: Vec<String> = seeded(Stack::Pytest, Guardrails::Strict, true)
            .into_iter()
            .map(|g| g.rule_id)
            .collect();
        let of = |code: &str| rule_of(&rules, "ruff", code).map(String::as_str);
        assert_eq!(of("F821"), Some("py.ruff.pyflakes"));
        assert_eq!(of("F401"), Some("py.ruff.unused"));
        assert_eq!(of("T201"), Some("py.ruff.forbid_debug"));
        // Each of two checks of one tool takes its own findings.
        let lint = vec!["py.ruff.pyflakes".to_owned()];
        assert_eq!(rule_of(&lint, "ruff", "F401"), None);
        // An existing repository has one rule for all that its tool finds.
        let own = vec!["py.ruff.lint".to_owned()];
        assert_eq!(rule_of(&own, "ruff", "F401"), Some(&own[0]));
    }

    #[test]
    fn strength_says_which_rules_a_new_project_starts_with() {
        let light = seeded(Stack::Pytest, Guardrails::Light, false);
        assert!(light.iter().all(|g| g.enabled));
        let told: Vec<_> = light.iter().filter(|g| g.warn_until.is_some()).collect();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].rule_id, "py.mypy.strict");
        let off = seeded(Stack::Pytest, Guardrails::Off, true);
        assert!(off.iter().all(|g| !g.enabled));
        assert!(checks(&off).is_empty() && packages(&off).is_empty());
        assert!(seeded(Stack::Go, Guardrails::Strict, true).is_empty());

        let all = seeded(Stack::Pytest, Guardrails::Strict, true);
        let named: Vec<_> = checks(&all)
            .into_iter()
            .filter_map(|c| match c {
                Check::GuardrailCheck(c) => Some(c.check_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            named,
            [
                "lint-ruff",
                "unused-ruff",
                "typecheck-mypy",
                "import-boundary-import-linter"
            ]
        );
    }
}
