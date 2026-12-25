//! Changes that are hard to undo (DESIGN.md §25.5 U57, §28.3 `oneway`, §30 X35), found by
//! fixed rules in what a change does to its files. No model is asked.
//!
//! A flag asks a person for a key press, so the rules prefer to miss a change over flagging
//! ordinary work: what a change only adds is seldom hard to undo, tests and prose never are.
//!
//! Pure functions, no I/O: the caller reads the two sides of each file.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use orch_contract::{
    DisplayText, MessageKey, MessageRef, OneWayFlag, OneWayKind, Scalar, SkeletonEntry, TextOrigin,
    WorkZone,
};
use regex::Regex;

use crate::casefold::casefold;
use crate::clean::clean_text;
use crate::model::{CardKind, CardSpec};
use crate::protected::{self, glob_match, matches_any};
use crate::sizing::{self, SensitiveClass};
use crate::{redact, testfiles};

/// One changed file with its text before and after. `None`: no file on that side. Both texts
/// are empty when one of them could not be read, so that only the path counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub path: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

macro_rules! pattern {
    ($($name:ident = $text:expr;)*) => {$(
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($text).expect(stringify!($name)));
    )*};
}

fn name_of(path: &str) -> String {
    casefold(path.rsplit('/').next().unwrap_or(path))
}

fn dirs(path: &str) -> Vec<String> {
    let mut parts: Vec<String> = path.split('/').map(casefold).collect();
    parts.pop();
    parts
}

/// A file of the product itself: no test, prose or other people's code.
fn product(path: &str) -> bool {
    const OTHERS: [&str; 5] = [
        "node_modules",
        "vendor",
        "third_party",
        "fixtures",
        "examples",
    ];
    !testfiles::is_test_file::<&str>(path, &[])
        && !["tests.rs", "test.rs"].contains(&name_of(path).as_str())
        && !testfiles::is_doc_file(path)
        && !dirs(path).iter().any(|d| OTHERS.contains(&d.as_str()))
}

pattern! {
    INLINE_TESTS = r"(?m)^#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{";
}

/// `text` without the tests that Rust keeps at the end of the file they are for.
fn shipped<'a>(path: &str, text: &'a str) -> &'a str {
    let tests = INLINE_TESTS.find(text);
    let tests = tests.filter(|_| testfiles::language(path) == Some("rust"));
    tests.map_or(text, |tests| &text[..tests.start()])
}

/// The lines of code of `text`, without blank lines and whole-line comments.
fn code(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|line| {
        let comment = ["//", "--", "/*", "*", "#"]
            .iter()
            .any(|c| line.starts_with(c));
        !line.is_empty() && (!comment || line.starts_with("#["))
    })
}

/// The lines of code in `text` that `than` does not have.
fn lines_beyond<'a>(text: &'a str, than: &str) -> Vec<&'a str> {
    let known: BTreeSet<&str> = code(than).collect();
    code(text).filter(|line| !known.contains(line)).collect()
}

// ---------------------------------------------------------------------------
// Databases

pattern! {
    // `0004_add_due_date.py`, `20250101_x/migration.sql`, `V4__x.sql`.
    NUMBERED = r"^(?:v\d|\d{3})";
    TABLE = r#"(?i)\bcreate\s+table\s+(?:if\s+not\s+exists\s+)?["'`\[]?([\w.]+)["'`\]]?\s*\("#;
    COLUMN = r"^\w+\s*(?::[^=]+)?=\s*(?:(?:\w+\.)?(?:Column|mapped_column)|models\.\w+(?:Field|Key))\(";
    ALTER = r"\bALTER\s+TABLE\b";
}

const PRISMA: &str = "schema.prisma";

/// A step that runs once against the databases there are.
fn is_migration(path: &str) -> bool {
    let (dirs, name) = (dirs(path), name_of(path));
    let has = |d: &str| dirs.iter().any(|x| x == d);
    let steps = ["migrations", "migration", "migrate"]
        .iter()
        .any(|d| has(d))
        || (has("alembic") && has("versions"));
    let numbered = NUMBERED.is_match(&name) || dirs.last().is_some_and(|d| NUMBERED.is_match(d));
    steps
        && product(path)
        && (name.ends_with(".sql")
            || testfiles::language(path).is_some() && (numbered || has("versions"))
            || name.ends_with(".rb") && numbered)
}

/// Each table `text` creates, with its columns written one way.
fn tables(text: &str) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for made in TABLE.captures_iter(text) {
        let body = &text[made.get(0).expect("the match").end()..];
        let mut depth = 1;
        let end = body.find(|c| {
            depth += i32::from(c == '(') - i32::from(c == ')');
            depth == 0
        });
        let body = body[..end.unwrap_or(body.len())]
            .lines()
            .map(|line| line.split_once("--").map_or(line, |(line, _)| line))
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        found.insert(casefold(&made[1]), body);
    }
    found
}

/// The lines of `text` that declare a column of a model.
fn columns(text: &str) -> impl Iterator<Item = String> {
    code(text)
        .filter(|line| COLUMN.is_match(line))
        .map(|line| line.split_whitespace().collect())
}

/// Whether a table or a column that was there is gone or different.
fn changes_schema(old: &str, new: &str, after: &After, sql: bool) -> bool {
    let tables = tables(old)
        .into_iter()
        .any(|(name, body)| after.tables.get(&name) != Some(&body));
    let columns = columns(old).any(|line| !after.columns.contains(&line));
    let alters = lines_beyond(new, old).iter().any(|line| {
        if sql {
            ALTER.is_match(&line.to_uppercase())
        } else {
            ALTER.is_match(line)
        }
    });
    tables || columns || alters
}

// ---------------------------------------------------------------------------
// Stored data

pattern! {
    WIPES = r"\b(?:DROP\s+(?:TABLE|COLUMN|DATABASE|SCHEMA)|TRUNCATE\s+(?:TABLE\s+)?\w)";
    // Every row of a table. The statement ends at a quote, a semicolon or the text's end.
    ALL_ROWS = r#"\b(?:DELETE\s+FROM\s+[\w."`\[\]]+|UPDATE\s+[\w.]+\s+SET\s[^;"`]*)([^;"`]*)"#;
    DOWN = r"(?im)^\s*--.*\b(?:down|rollback|undo)\b|^\s*def\s+downgrade\b|\bdown\s*[(=:]";
}

/// Whether the change adds SQL that throws stored rows, columns or tables away. In code only
/// SQL in capitals counts, so that no sentence is taken for a statement. The way back of a
/// migration drops what the way there makes, which is no loss of its own.
fn wipes_data(path: &str, old: &str, new: &str) -> bool {
    let name = name_of(path);
    let sql = name.ends_with(".sql");
    if name.ends_with("down.sql") {
        return false;
    }
    let forward = DOWN.find(new).filter(|_| is_migration(path));
    let forward = forward.map_or(new, |down| &new[..down.start()]);
    let whole = if sql {
        forward.to_uppercase()
    } else {
        forward.into()
    };
    let before = if sql { old.to_uppercase() } else { old.into() };
    let added = lines_beyond(&whole, &before);
    let there = code(&whole).collect::<Vec<_>>().join("\n");
    added.iter().any(|line| WIPES.is_match(line))
        || ALL_ROWS.find_iter(&there).any(|statement| {
            // The condition can be in a string of its own after this one.
            let rest = &there[statement.end()..];
            let rest = &rest[..rest.find([')', ';']).unwrap_or(rest.len())];
            let text = statement.as_str();
            let first = text.lines().next().unwrap_or(text);
            !text.contains("WHERE")
                && !rest.contains("WHERE")
                && added.iter().any(|line| line.contains(first))
        })
}

pattern! {
    FORMAT_VERSION =
        r#"\b(\w*(?:SCHEMA|FORMAT|STORAGE|STATE|DATA|DB|FILE)_VERSION)\b[^=\n]{0,24}=\s*["']?(\d+)"#;
    SERIAL_NAME = r#"(?:\brename\s*=\s*|\bjson:|@JsonProperty\(|@SerializedName\(|\b(?:serialization_)?alias\s*=\s*)["']([\w.-]+)"#;
    WRITES_FILE = r"\bjson\.dump\(|\blocalStorage\.setItem\(|\bwriteFile(?:Sync)?\(";
    KEY = r#"["'](\w+)["']\s*:"#;
}

/// What a stored name or number was and what it is now. One that is only added needs nothing
/// from the data there is.
fn renamed_field(old: &str, new: &str) -> Option<(String, String)> {
    let versions = |text: &str| -> BTreeMap<String, String> {
        FORMAT_VERSION
            .captures_iter(text)
            .map(|c| (c[1].to_owned(), c[2].to_owned()))
            .collect()
    };
    let now = versions(new);
    for (name, was) in versions(old) {
        if let Some(is) = now.get(&name).filter(|is| **is != was) {
            return Some((format!("{name} = {was}"), format!("{name} = {is}")));
        }
    }
    let one_for_one = |names: &Regex| {
        let of = |text: &str| -> BTreeSet<String> {
            names.captures_iter(text).map(|c| c[1].to_owned()).collect()
        };
        let (was, is) = (of(old), of(new));
        let mut gone = was.difference(&is);
        let mut come = is.difference(&was);
        match (gone.next(), come.next(), gone.next(), come.next()) {
            (Some(from), Some(to), None, None) => Some((from.clone(), to.clone())),
            _ => None,
        }
    };
    let stores = WRITES_FILE.is_match(old) && WRITES_FILE.is_match(new);
    one_for_one(&SERIAL_NAME).or_else(|| stores.then(|| one_for_one(&KEY)).flatten())
}

// ---------------------------------------------------------------------------
// What others call

pattern! {
    PY_ROUTE = r#"(?m)^\s*@\w[\w.]*\.(get|post|put|patch|delete|route|api_route|websocket)\(\s*(?:path\s*=\s*|rule\s*=\s*)?["'](/[^"']*|)["']"#;
    PY_URL = r#"(?:\b(?:re_)?path|\.register)\(\s*r?["']([^"']*)["']\s*,"#;
    JS_ROUTE = r#"\b(?:app|router|server|fastify|\w+Router)\.(get|post|put|patch|delete|all|route)\(\s*["'`](/[^"'`]*)["'`]"#;
    GO_ROUTE = r#"\.(HandleFunc|Handle|GET|POST|PUT|PATCH|DELETE)\(\s*"([^"]*/[^"]*)"\s*,"#;
    RUST_ROUTE = r#"(?:\.(route)\(\s*|#\[(get|post|put|patch|delete)\()"(/[^"]*)""#;
    // The front part of the addresses that another router answers.
    PY_MOUNT = r#"\b(?:url_)?prefix\s*=\s*["'](/[^"']*)["']"#;
    JS_MOUNT = r#"\b(?:app|router|server|\w+Router)\.use\(\s*["'`](/[^"'`]*)["'`]\s*,|\.register\([^;]{0,200}?\bprefix:\s*["'`](/[^"'`]*)["'`]"#;
    GO_MOUNT = r#"\.(?:Group|Route|Mount|PathPrefix)\(\s*"(/[^"]*)""#;
    RUST_MOUNT = r#"\.nest(?:_service)?\(\s*"(/[^"]*)"|\bscope\(\s*"(/[^"]*)""#;
    VERB = r"\b(?:GET|POST|PUT|PATCH|DELETE)\b";
    FOLDER_PARAMETER = r"^\[.*\]$";
    PARAMETER = r"\{[^}]*\}|<[^>]*>|:\w+";

    PY_FLAGS = r"\b(?:add_argument|option)\(([^)]{0,300})";
    FLAG = r#"["'](--?[A-Za-z][\w-]*)["']"#;
    PY_COMMAND = r#"\badd_parser\(\s*["']([\w-]+)["']|@\w+\.command\(\s*["']([\w-]+)["']"#;
    JS_FLAG = r#"\.(?:option|requiredOption)\(\s*["'`][^"'`]*?(--[\w-]+)"#;
    RUST_FLAG = r#"\blong\s*=\s*"([\w-]+)"|\.long\("([\w-]+)"\)"#;
    // An option that clap names after its field, and the enum whose variants are subcommands.
    RUST_ARG = r"#\[(?:arg|clap)\(([^#]*?)\)\]\s*(?:(?://[^\n]*|#\[[^\]]*\])\s*)*(?:pub(?:\([^)]*\))?\s+)?(\w+)\s*:";
    RUST_LONG = r"(?:^|,)\s*long\s*(?:,|$)";
    RUST_ALIAS = r#"\b(?:visible_)?alias\s*=\s*"([\w-]+)""#;
    RUST_COMMANDS = r"#\[derive\([^\]]*\bSubcommand\b[^\]]*\)\][^{;]*\benum\s+\w+\s*\{([^\n]*\n(?:[ \t]+[^\n]*\n|\n)*)";
    RUST_VARIANT = r#"(?m)^(?:    |\t)(?:([A-Z]\w*)\s*(?:[,({]|$)|#\[(?:command|clap)\([^\n]*\bname\s*=\s*"([\w-]+)")"#;
    GO_FLAG = r#"\b(?:flag|[Ff]lags\(\))\.\w+\(\s*(?:&[\w.]+,\s*)?"([\w-]+)""#;

    PY_ALL = r"(?s)\b__all__\s*(?::[^=]+)?=\s*[\[(](.*?)[\])]";
    QUOTED = r#"["'](\w+)["']"#;
    PY_IMPORT = r"(?m)^from\s+(\S+)\s+import\s+(?:\(([^)]*)\)|(.+))$";
    JS_EXPORT = r"\bexport\s+(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:function\*?|class|const|let|var|type|interface|enum)\s+(\w+)";
    JS_NAMES = r"\bexport\s*(?:type\s*)?\{([^}]*)\}";
    RUST_ITEM = r"(?m)^pub\s+(?:(?:async|const|unsafe)\s+)*(?:fn|struct|enum|trait|type|static|mod|const)\s+(\w+)";
    RUST_USE = r"(?m)^pub\s+use\s+([^;]+);";
    LAST_NAME = r"(\w+)\s*$";

    PROTO = r"\b(?:message|enum|service|rpc)\s+(\w+)|\b(\w+)\s*=\s*\d+\s*[;\[]";
    GRAPHQL = r"(?m)^\s*(?:type|input|enum|interface|scalar|union)\s+(\w+)|^\s+(\w+)\s*(?:\([^)]*\))?\s*:";
    API_PATH = r#"(?m)^\s*["']?(/[^"'\s:]*)["']?\s*:"#;
}

/// The names in a list such as `a, b as c`, as others see them.
fn listed(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split([',', '\n'])
        .filter_map(|item| LAST_NAME.captures(item.split('#').next().unwrap_or(item).trim()))
        .map(|name| name[1].to_owned())
}

/// The verb of the front part of an address, which another router answers.
const MOUNT: &str = "mount";

/// The address a file of Next.js answers by its place alone.
fn file_route(path: &str) -> Option<String> {
    let (stem, _) = path.rsplit_once('.')?;
    let mut parts: Vec<&str> = stem.split('/').collect();
    let api = parts.windows(2).position(|d| d == ["pages", "api"]);
    let parts = if let Some(pages) = api {
        if parts.last() == Some(&"index") {
            parts.pop();
        }
        parts.split_off(pages + 1)
    } else {
        parts.pop().filter(|name| *name == "route")?;
        let app = parts.iter().position(|d| *d == "app")?;
        parts.split_off(app + 1)
    };
    // `(shop)` only sorts files, and `[id]` is a parameter.
    let parts = parts.iter().filter(|d| !d.starts_with('('));
    let at: Vec<_> = parts
        .map(|d| FOLDER_PARAMETER.replace(d, "{}").into_owned())
        .collect();
    Some(format!("/{}", at.join("/")))
}

/// The HTTP addresses `text` answers, as (verb, address). The name of a parameter is no part
/// of an address.
fn routes(path: &str, text: &str) -> BTreeSet<(String, String)> {
    let mut found = BTreeSet::new();
    let mounts = match testfiles::language(path) {
        Some("python") => Some(&PY_MOUNT),
        Some("js") => Some(&JS_MOUNT),
        Some("go") => Some(&GO_MOUNT),
        Some("rust") => Some(&RUST_MOUNT),
        _ => None,
    };
    let mut add = |verb: &str, at: &str| {
        let at = PARAMETER.replace_all(at, "{}");
        found.insert((verb.to_lowercase(), at.trim_end_matches('/').to_owned()));
    };
    for c in mounts.iter().flat_map(|m| m.captures_iter(text)) {
        let at = c.iter().skip(1).flatten().map(|m| m.as_str());
        at.filter(|at| *at != "/").for_each(|at| add(MOUNT, at));
    }
    match testfiles::language(path) {
        Some("python") => {
            for c in PY_ROUTE.captures_iter(text) {
                add(&c[1], &c[2]);
            }
            if name_of(path) == "urls.py" {
                for c in PY_URL.captures_iter(text) {
                    add("route", &c[1]);
                }
            }
        }
        Some("js") => {
            for c in JS_ROUTE.captures_iter(text) {
                add(&c[1], &c[2]);
            }
            if let Some(at) = file_route(path) {
                let exports = text.lines().filter(|l| l.starts_with("export "));
                for line in exports {
                    let name = line.split(['=', '(']).next().unwrap_or(line);
                    VERB.find_iter(name).for_each(|v| add(v.as_str(), &at));
                    if at.starts_with("/api") && line.starts_with("export default") {
                        add("route", &at);
                    }
                }
            }
        }
        Some("go") => {
            for c in GO_ROUTE.captures_iter(text) {
                let verb = if c[1].starts_with("Handle") {
                    "route"
                } else {
                    &c[1]
                };
                add(verb, &c[2]);
            }
        }
        Some("rust") => {
            for c in RUST_ROUTE.captures_iter(text) {
                add(c.get(1).or(c.get(2)).map_or("route", |v| v.as_str()), &c[3]);
            }
        }
        _ => {}
    }
    found
}

/// `ShowAll` as a program is asked for it: `show-all`.
fn kebab(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_uppercase() && !out.is_empty() {
            out.push('-');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// The options and subcommands a program takes.
fn flags(path: &str, text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut all = |names: &Regex| {
        for c in names.captures_iter(text) {
            found.extend(c.iter().skip(1).flatten().map(|m| m.as_str().to_owned()));
        }
    };
    match testfiles::language(path) {
        Some("python") => {
            all(&PY_COMMAND);
            for call in PY_FLAGS.captures_iter(text) {
                found.extend(FLAG.captures_iter(&call[1]).map(|c| c[1].to_owned()));
            }
        }
        Some("js") => all(&JS_FLAG),
        Some("rust") => {
            all(&RUST_FLAG);
            for arg in RUST_ARG.captures_iter(text) {
                if RUST_LONG.is_match(&arg[1]) {
                    found.insert(arg[2].replace('_', "-"));
                }
                let kept = RUST_ALIAS.captures_iter(&arg[1]);
                found.extend(kept.map(|c| c[1].to_owned()));
            }
            for commands in RUST_COMMANDS.captures_iter(text) {
                let mut named = None;
                for c in RUST_VARIANT.captures_iter(&commands[1]) {
                    if let Some(name) = c.get(2) {
                        named = Some(name.as_str().to_owned());
                    } else {
                        found.insert(named.take().unwrap_or_else(|| kebab(&c[1])));
                    }
                }
            }
        }
        Some("go") => all(&GO_FLAG),
        _ => {}
    }
    found
}

/// Whether `path` is the one file a package shows to others, not one of a part inside it.
fn package_entry(path: &str) -> bool {
    let mut dirs = dirs(path);
    if dirs
        .first()
        .is_some_and(|d| d == "packages" || d == "crates")
        && dirs.len() > 1
    {
        dirs.drain(..2);
    }
    if dirs.first().is_some_and(|d| d == "src" || d == "lib") {
        dirs.remove(0);
    }
    match name_of(path).as_str() {
        "__init__.py" => dirs.len() == 1,
        "index.ts" | "index.js" | "index.mjs" | "index.d.ts" | "lib.rs" => dirs.is_empty(),
        _ => false,
    }
}

/// The names `path` offers to others. A function that no package lists is the project's own.
fn exports(path: &str, text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let entry = package_entry(path);
    let each = |names: &Regex, found: &mut BTreeSet<String>| {
        for c in names.captures_iter(text) {
            found.extend(c.iter().skip(1).flatten().map(|m| m.as_str().to_owned()));
        }
    };
    match testfiles::language(path) {
        Some("python") => {
            for all in PY_ALL.captures_iter(text) {
                found.extend(QUOTED.captures_iter(&all[1]).map(|c| c[1].to_owned()));
            }
            if entry {
                // What a package imports from elsewhere is for its own use.
                let own = path.rsplit('/').nth(1).unwrap_or_default();
                let of = |module: &str| module.starts_with('.') || module.starts_with(own);
                for c in PY_IMPORT.captures_iter(text).filter(|c| of(&c[1])) {
                    let names = c.get(2).or(c.get(3)).map_or("", |m| m.as_str());
                    found.extend(listed(names).filter(|n| !n.starts_with('_')));
                }
            }
        }
        Some("js") if entry => {
            each(&JS_EXPORT, &mut found);
            for c in JS_NAMES.captures_iter(text) {
                found.extend(listed(&c[1]));
            }
        }
        Some("rust") if entry => {
            each(&RUST_ITEM, &mut found);
            for c in RUST_USE.captures_iter(text) {
                found.extend(listed(&c[1].replace(['{', '}'], ",")));
            }
        }
        _ => {}
    }
    let name = name_of(path);
    if name.ends_with(".proto") {
        each(&PROTO, &mut found);
    } else if name.ends_with(".graphql") {
        each(&GRAPHQL, &mut found);
    } else if name.starts_with("openapi.") || name.starts_with("swagger.") {
        let paths = API_PATH.captures_iter(text);
        found.extend(paths.map(|c| PARAMETER.replace_all(&c[1], "{}").into_owned()));
    }
    found
}

/// What the changed files hold together after the change, so that what only moved from one file
/// to another counts as there.
#[derive(Default)]
struct After {
    tables: BTreeMap<String, String>,
    columns: BTreeSet<String>,
    routes: BTreeSet<(String, String)>,
    /// The front parts of addresses that there were before the change.
    fronts: BTreeSet<String>,
    flags: BTreeSet<String>,
}

impl After {
    /// Whether `verb` still answers at `at`, which can be written whole or as the front part of
    /// a router and the rest. A verb that is gone answers when the address takes any verb.
    fn takes(&self, verb: &str, at: &str) -> bool {
        let any = |v: &str| matches!(v, "route" | "all" | "api_route");
        let there = |at: &str| {
            self.routes
                .iter()
                .any(|(v, a)| a == at && v != MOUNT && (v == verb || any(v) || any(verb)))
        };
        there(at)
            || self.routes.iter().any(|(v, front)| {
                let rest = at.strip_prefix(front.as_str());
                v == MOUNT && rest.is_some_and(|r| (r.is_empty() || r.starts_with('/')) && there(r))
            })
    }

    fn answers(&self, (verb, at): &(String, String)) -> bool {
        if verb == MOUNT {
            let under = |a: &str| {
                a.strip_prefix(at.as_str())
                    .is_some_and(|r| r.starts_with('/'))
            };
            return self.routes.iter().any(|(_, a)| a == at || under(a));
        }
        let whole = |front: &String| self.takes(verb, &format!("{front}{at}"));
        self.takes(verb, at) || self.fronts.iter().any(whole)
    }
}

// ---------------------------------------------------------------------------
// Packages, access, license, releases

pattern! {
    // `gem "rails", "~> 7.1"`, `spec.add_dependency "x", "1"` and `"vendor/name": "^2.0"`.
    PACKAGE = r#"(?:\bgem|\w+\.add_\w*dependency)\s*\(?\s*["']([\w.-]+)["'](?:\s*,\s*["'][^\d"']*(\d+))?|"([\w.-]+/[\w.-]+)"\s*:\s*"[^\d"]*(\d+)?"#;
    LICENSED = r#"(?m)^\s*["']?license["']?\s*[:=]\s*(.+?),?\s*$"#;
}

/// The packages of a manifest that the manager leaves to its cards ([`crate::dependencies`]
/// keeps the others), with their major versions.
fn packages(text: &str) -> BTreeMap<String, Option<String>> {
    PACKAGE
        .captures_iter(text)
        .filter_map(|c| {
            let of = |n: usize| c.get(n).map(|m| m.as_str().to_owned());
            Some((of(1).or(of(3))?, of(2).or(of(4))))
        })
        .collect()
}

fn new_major(path: &str, old: &str, new: &str) -> bool {
    let left = ["gemfile", "composer.json"].contains(&name_of(path).as_str())
        || name_of(path).ends_with(".gemspec");
    left && {
        let was = packages(old);
        packages(new)
            .iter()
            .any(|(name, major)| match was.get(name) {
                None => true,
                Some(old) => major.is_some() && old.is_some() && major != old,
            })
    }
}

/// Words that name a file about who may do what, beyond those of §8.3.
const ACCESS: [&str; 7] = [
    "permission",
    "permissions",
    "rbac",
    "acl",
    "secrets",
    "credentials",
    "password",
];

/// A component of a page draws, and decides nothing about access.
fn is_access(path: &str) -> bool {
    let draws = [".tsx", ".jsx"].iter().any(|s| name_of(path).ends_with(s));
    testfiles::language(path).is_some()
        && !draws
        && product(path)
        && (sizing::sensitive_class(path) == Some(SensitiveClass::Auth)
            || sizing::tokens(path)
                .iter()
                .any(|t| ACCESS.contains(&t.as_str())))
}

fn is_license(path: &str) -> bool {
    let name = name_of(path);
    let stem = name.split(['.', '-']).next().unwrap_or(&name);
    ["license", "licence", "copying"].contains(&stem)
        && testfiles::language(path).is_none()
        && dirs(path).is_empty()
}

fn changes_license(path: &str, old: Option<&str>, new: Option<&str>) -> bool {
    let (was, is) = (old.unwrap_or_default(), new.unwrap_or_default());
    if is_license(path) {
        // A new year in the copyright line changes no term.
        let terms = |text: &str| -> String { text.chars().filter(|c| c.is_alphabetic()).collect() };
        return old.is_none() || new.is_none() || was.is_empty() || terms(was) != terms(is);
    }
    let manifest = ["pyproject.toml", "package.json", "cargo.toml"];
    let of = |text: &str| LICENSED.captures(text).map(|c| c[1].to_owned());
    manifest.contains(&name_of(path).as_str()) && of(was).is_some_and(|l| of(is) != Some(l))
}

/// CI and releases. Hooks that run at a commit release nothing.
fn is_release(path: &str) -> bool {
    const HOOKS: [&str; 4] = [
        ".pre-commit-config.yaml",
        ".husky/**",
        "lefthook.yml",
        ".githooks/**",
    ];
    const RELEASES: [&str; 2] = ["**/.goreleaser.yml", "**/.goreleaser.yaml"];
    !testfiles::is_doc_file(path)
        && !matches_any(path, &HOOKS, true)
        && (matches_any(path, protected::CI_GLOBS, true) || matches_any(path, &RELEASES, true))
}

// ---------------------------------------------------------------------------

/// The hard-to-undo parts of a change, at most one flag of each kind, in the order of
/// [`OneWayKind::ALL`].
#[must_use]
pub fn classify(files: &[Changed]) -> Vec<OneWayFlag> {
    let sides = |file: &Changed| {
        let text = |side: &Option<String>| {
            let text = side.as_deref().unwrap_or_default();
            shipped(&file.path, text).to_owned()
        };
        (text(&file.old), text(&file.new))
    };
    let mut after = After::default();
    for file in files.iter().filter(|f| product(&f.path)) {
        let (old, new) = sides(file);
        if !is_migration(&file.path) {
            after.tables.extend(tables(&new));
            after.columns.extend(columns(&new));
        }
        after.routes.extend(routes(&file.path, &new));
        let fronts = routes(&file.path, &old).into_iter();
        let fronts = fronts.filter(|(verb, _)| verb == MOUNT);
        after.fronts.extend(fronts.map(|(_, at)| at));
        after.flags.extend(flags(&file.path, &new));
    }
    let mut found: BTreeMap<OneWayKind, Vec<&str>> = BTreeMap::new();
    let mut renamed = None;
    for file in files {
        let path = file.path.as_str();
        let (old, new) = sides(file);
        let mut flag = |kind, applies: bool| {
            if applies {
                found.entry(kind).or_default().push(path);
            }
        };
        flag(
            OneWayKind::License,
            changes_license(path, file.old.as_deref(), file.new.as_deref()),
        );
        flag(OneWayKind::CiRelease, is_release(path));
        if !product(path) {
            continue;
        }
        let sql = name_of(path).ends_with(".sql");
        let schema = is_migration(path)
            || changes_schema(&old, &new, &after, sql)
            || name_of(path) == PRISMA && !lines_beyond(&old, &new).is_empty();
        flag(OneWayKind::DbMigration, schema);
        let kept = exports(path, &new);
        let called = routes(path, &old).iter().any(|r| !after.answers(r))
            || flags(path, &old).iter().any(|f| !after.flags.contains(f))
            || exports(path, &old).iter().any(|name| !kept.contains(name));
        flag(OneWayKind::PublicApi, called);
        flag(OneWayKind::DependencyMajor, new_major(path, &old, &new));
        let written = testfiles::language(path).is_some();
        let field = written.then(|| renamed_field(&old, &new)).flatten();
        flag(OneWayKind::DataFormat, field.is_some());
        renamed = renamed.or(field);
        // A file that is new locks nobody out: nobody came in by it yet.
        let access = file.old.is_some()
            && is_access(path)
            && !(lines_beyond(&old, &new).is_empty() && lines_beyond(&new, &old).is_empty());
        flag(OneWayKind::AuthPermission, access);
        flag(
            OneWayKind::DestructiveData,
            (sql || written) && wipes_data(path, &old, &new),
        );
    }
    let field = renamed.unwrap_or_default();
    found
        .into_iter()
        .map(|(kind, paths)| flag(kind, paths, &field))
        .collect()
}

/// What planned files say before anything is written: the kinds a path alone tells. `there`
/// are the files the project has. A pattern counts for what it names, not for all it covers.
fn planned<'a>(globs: impl Iterator<Item = &'a str>, there: &[String]) -> Option<Vec<OneWayFlag>> {
    const SCHEMAS: [&str; 3] = ["schema.sql", "structure.sql", PRISMA];
    let mut found: BTreeMap<OneWayKind, BTreeSet<&str>> = BTreeMap::new();
    for glob in globs {
        let steps = ["migrations", "migrate", "alembic"];
        let named = |d: &&str| steps.contains(&casefold(d).as_str());
        let schema = SCHEMAS.contains(&name_of(glob).as_str())
            || glob.split('/').any(|d| named(&d)) && testfiles::language(glob).is_none()
            || is_migration(glob);
        let access = || {
            let narrow = protected::literal_prefix(glob);
            sizing::tokens(&narrow).iter().any(|t| {
                ACCESS.contains(&t.as_str())
                    || sizing::sensitive_class(t) == Some(SensitiveClass::Auth)
            }) && there
                .iter()
                .any(|p| is_access(p) && glob_match(p, glob, true))
        };
        let kinds = [
            (OneWayKind::DbMigration, schema && product(glob)),
            (OneWayKind::AuthPermission, access()),
            (OneWayKind::License, is_license(glob)),
            (OneWayKind::CiRelease, is_release(glob)),
        ];
        for (kind, _) in kinds.into_iter().filter(|(_, applies)| *applies) {
            found.entry(kind).or_default().insert(glob);
        }
    }
    let flags = found
        .into_iter()
        .map(|(kind, paths)| flag(kind, paths.into_iter().collect(), &Default::default()))
        .collect::<Vec<_>>();
    // Paths do not show everything, so finding nothing in them is no answer (§27.7).
    (!flags.is_empty()).then_some(flags)
}

/// What a design plans that is hard to undo later.
#[must_use]
pub fn of_design(zones: &[WorkZone], skeleton: &[SkeletonEntry]) -> Option<Vec<OneWayFlag>> {
    let zones = zones.iter().flat_map(|z| &z.owns_paths);
    let paths = zones.chain(skeleton.iter().map(|e| &e.path));
    planned(paths.map(String::as_str), &[])
}

/// What the cards of a plan will change that is hard to undo later.
#[must_use]
pub fn of_plan(specs: &[CardSpec], there: &[String]) -> Option<Vec<OneWayFlag>> {
    let work = specs.iter().filter(|s| s.kind != CardKind::Test);
    planned(work.flat_map(|s| &s.owns_paths).map(String::as_str), there)
}

pub(crate) fn flag(kind: OneWayKind, paths: Vec<&str>, field: &(String, String)) -> OneWayFlag {
    use MessageKey as K;
    let (why, undo) = match kind {
        OneWayKind::DbMigration => (K::OneWayDbMigrationWhy, K::OneWayDbMigrationUndo),
        OneWayKind::PublicApi => (K::OneWayPublicApiWhy, K::OneWayPublicApiUndo),
        OneWayKind::DependencyMajor => (K::OneWayDependencyMajorWhy, K::OneWayDependencyMajorUndo),
        OneWayKind::DataFormat => (K::OneWayDataFormatWhy, K::OneWayDataFormatUndo),
        OneWayKind::AuthPermission => (K::OneWayAuthPermissionWhy, K::OneWayAuthPermissionUndo),
        OneWayKind::DestructiveData => (K::OneWayDestructiveDataWhy, K::OneWayDestructiveDataUndo),
        OneWayKind::License => (K::OneWayLicenseWhy, K::OneWayLicenseUndo),
        _ => (K::OneWayCiReleaseWhy, K::OneWayCiReleaseUndo),
    };
    let said = |key| MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    };
    let (mut why, mut undo) = (said(why), said(undo));
    if kind == OneWayKind::DataFormat {
        let text =
            |name: &str| DisplayText::new(clean_text(&redact::redact(name)), TextOrigin::Worker);
        why.text_args = BTreeMap::from([
            ("field_from".to_owned(), text(&field.0)),
            ("field_to".to_owned(), text(&field.1)),
        ]);
        // One card brings the old format back, as one card changed it.
        undo.args.insert("cards".to_owned(), Scalar::Int(1));
    }
    let left_out = paths.len().saturating_sub(OneWayFlag::PATHS_MAX);
    let named = paths.into_iter().take(OneWayFlag::PATHS_MAX);
    OneWayFlag {
        kind,
        paths: named.map(str::to_owned).collect(),
        why,
        undo,
        judge_note: None,
        approval: None,
        paths_left_out: i64::try_from(left_out).ok().filter(|n| *n > 0),
    }
}

#[cfg(test)]
mod tests;
