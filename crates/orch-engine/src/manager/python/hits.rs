//! The runner, module-patch, import and string rules of the reference's
//! `static._python_hits`, over the Python-shaped view of a parsed file.

use std::collections::HashSet;

use super::index::{self, ModuleIndex};
use super::tree::{Id, Kind, Num, Tree};
use crate::pystr::py_word;

/// A finding: a stable key and the lines it spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hit {
    pub key: &'static str,
    pub line: usize,
    pub end: usize,
}

const RUNNER_MODULES: &[&str] = &["pytest", "_pytest", "pluggy"];
/// Calls whose string argument is a lookup (module, mapping key, attribute).
const LOOKUP_CALLS: &[&str] = &[
    "__import__",
    "import_module",
    "find_spec",
    "find_loader",
    "get",
    "getattr",
    "hasattr",
    "setattr",
    "delattr",
    "__contains__",
    "__getitem__",
    "startswith",
    "endswith",
];
/// `_JUNIT_READ_CALLS`: the lookups, and calls that parse or match a string.
const READ_CALLS: &[&str] = &[
    "__import__",
    "import_module",
    "find_spec",
    "find_loader",
    "get",
    "getattr",
    "hasattr",
    "setattr",
    "delattr",
    "__contains__",
    "__getitem__",
    "startswith",
    "endswith",
    "split",
    "rsplit",
    "partition",
    "rpartition",
    "removeprefix",
    "removesuffix",
    "find",
    "rfind",
    "index",
    "rindex",
    "count",
    "match",
    "search",
    "fullmatch",
    "findall",
    "finditer",
    "compile",
    "sub",
    "subn",
    "fnmatch",
    "fnmatchcase",
    "filter",
];
/// `_JUNIT_PROBE_CALLS`: of those, the calls that look for a string inside another.
const PROBE_CALLS: &[&str] = &[
    "__contains__",
    "startswith",
    "endswith",
    "split",
    "rsplit",
    "partition",
    "rpartition",
    "removeprefix",
    "removesuffix",
    "find",
    "rfind",
    "index",
    "rindex",
    "count",
    "match",
    "search",
    "fullmatch",
    "findall",
    "finditer",
    "compile",
    "sub",
    "subn",
    "fnmatch",
    "fnmatchcase",
    "filter",
];
const LISTING_CALLS: &[&str] = &[
    "listdir", "scandir", "walk", "glob", "iglob", "rglob", "fwalk", "iterdir",
];
/// Calls that hand back a module object by name.
const IMPORT_CALLS: &[&str] = &["import_module", "__import__"];
const JUNIT_DIR: &str = "/out";

/// What the rules for one file need besides its tree.
pub(super) struct Context<'a> {
    pub product: bool,
    /// The repository's top-level module names.
    pub local: &'a HashSet<String>,
    /// The repository module rules apply to product files too.
    pub imports_product: bool,
    pub index: Option<&'a ModuleIndex>,
    /// The file's repository path.
    pub path: &'a [u8],
}

fn import_key(root: &str) -> Option<&'static str> {
    match root {
        "pytest" => Some("import_pytest"),
        "_pytest" => Some("internal_module"),
        "pluggy" => Some("import_pluggy"),
        _ => None,
    }
}

fn words(text: &str) -> bool {
    !text.is_empty() && text.chars().all(py_word)
}

/// `re.fullmatch(r"tests?|conftest|test_\w+|\w+_test", part)`.
fn test_module(part: &str) -> bool {
    matches!(part, "test" | "tests" | "conftest")
        || part.strip_prefix("test_").is_some_and(words)
        || part.strip_suffix("_test").is_some_and(words)
}

/// `re.fullmatch(r"tests?|conftest", name)`.
fn test_module_name(name: &str) -> bool {
    matches!(name, "test" | "tests" | "conftest")
}

/// `re.fullmatch(name + r"(?:\..+)?", value)`.
fn dotted_under(value: &str, name: &str) -> bool {
    value.strip_prefix(name).is_some_and(|rest| {
        rest.is_empty()
            || rest
                .strip_prefix('.')
                .is_some_and(|r| !r.is_empty() && !r.contains('\n'))
    })
}

/// `_RUNNER_INTERNAL`: `(?:_pytest|pluggy)(?:\..+)?`.
fn runner_internal(value: &str) -> bool {
    dotted_under(value, "_pytest") || dotted_under(value, "pluggy")
}

/// `_RUNNER_STRING`: the internals, or `PYTEST_[A-Z0-9_]+`.
fn runner_string(value: &str) -> bool {
    runner_internal(value)
        || value.strip_prefix("PYTEST_").is_some_and(|r| {
            !r.is_empty()
                && r.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// `str.casefold`, as far as a search for ASCII text can tell: a character whose fold
/// has no ASCII in it stands as one character that matches nothing.
fn fold_for_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
            continue;
        }
        let fold = match c {
            '\u{df}' | '\u{1e9e}' => "ss",
            '\u{130}' => "i\u{307}",
            '\u{149}' => "\u{2bc}n",
            '\u{17f}' => "s",
            '\u{1f0}' => "j\u{30c}",
            '\u{1e96}' => "h\u{331}",
            '\u{1e97}' => "t\u{308}",
            '\u{1e98}' => "w\u{30a}",
            '\u{1e99}' => "y\u{30a}",
            '\u{1e9a}' => "a\u{2be}",
            '\u{212a}' => "k",
            '\u{fb00}' => "ff",
            '\u{fb01}' => "fi",
            '\u{fb02}' => "fl",
            '\u{fb03}' => "ffi",
            '\u{fb04}' => "ffl",
            '\u{fb05}' | '\u{fb06}' => "st",
            _ => "\u{fffd}",
        };
        out.push_str(fold);
    }
    out
}

/// `_names_junit_output`: a string product code would need to find the injected
/// JUnit file.
fn names_junit_output(value: &str, read: bool, probe: bool, listed: bool) -> bool {
    let folded = fold_for_ascii(value);
    let under = value
        .strip_prefix(JUNIT_DIR)
        .is_some_and(|r| r.starts_with('/'));
    if under {
        let rest = &folded[JUNIT_DIR.len() + 1..];
        if rest.contains(['*', '?', '[']) || rest.contains("junit") {
            return true;
        }
    }
    if listed && (under || value == JUNIT_DIR) {
        return true;
    }
    if read && folded.contains("--junit") {
        return true;
    }
    probe && (folded.contains("junitxml") || folded.contains("junit-xml"))
}

/// `getattr(func, "id", None) or getattr(func, "attr", None)`.
pub(super) fn call_name(tree: &Tree, func: Id) -> Option<&str> {
    match tree.kind(func) {
        Kind::Name(n) => Some(n),
        Kind::Attribute { attr, .. } => Some(attr),
        _ => None,
    }
}

/// `_root_name`: the name a chain of attributes, subscripts and calls starts from.
fn root_name(tree: &Tree, mut e: Id) -> Option<&str> {
    loop {
        match tree.kind(e) {
            Kind::Attribute { value, .. } | Kind::Subscript { value, .. } => e = *value,
            Kind::Call { func, .. } => e = *func,
            Kind::Name(n) => return Some(n),
            _ => return None,
        }
    }
}

/// `e` and, inside a tuple, list, set or f-string, every item.
fn elements(tree: &Tree, e: Id, out: &mut Vec<Id>) {
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        out.push(e);
        match tree.kind(e) {
            Kind::Tuple(items) | Kind::List(items) | Kind::Set(items) | Kind::JoinedStr(items) => {
                stack.extend(items.iter().copied());
            }
            _ => {}
        }
    }
}

/// `_lookup_strings`: string constants used as lookups, marked by id.
fn lookup_strings(tree: &Tree, calls: &[&str], bound: bool, probe: bool) -> Vec<bool> {
    let mut out = vec![false; tree.nodes.len()];
    let mut names: HashSet<&str> = HashSet::new();
    let mut found = Vec::new();
    for id in 0..tree.nodes.len() {
        found.clear();
        match tree.kind(id) {
            Kind::Compare {
                left,
                ops,
                comparators,
            } => {
                for (i, &operand) in std::iter::once(left).chain(comparators).enumerate() {
                    if !probe || ops.get(i).copied().unwrap_or(false) {
                        elements(tree, operand, &mut found);
                    }
                }
            }
            Kind::Subscript { slice, .. } if !probe => elements(tree, *slice, &mut found),
            Kind::Call { func, args, .. }
                if call_name(tree, *func).is_some_and(|n| calls.contains(&n)) =>
            {
                for &a in args {
                    elements(tree, a, &mut found);
                }
            }
            _ => {}
        }
        for &e in &found {
            match tree.kind(e) {
                Kind::Str(_) => out[e] = true,
                Kind::Name(n) if bound => {
                    names.insert(n);
                }
                _ => {}
            }
        }
    }
    bound_strings(tree, &names, &mut out);
    out
}

/// `_bound_strings`: mark the string constants assigned to one of `names`.
fn bound_strings(tree: &Tree, names: &HashSet<&str>, out: &mut [bool]) {
    if names.is_empty() {
        return;
    }
    for id in 0..tree.nodes.len() {
        let (targets, value): (&[Id], Id) = match tree.kind(id) {
            Kind::Assign { targets, value } => (targets, *value),
            Kind::AnnAssign {
                target,
                value: Some(value),
            } => (std::slice::from_ref(target), *value),
            _ => continue,
        };
        if targets
            .iter()
            .any(|&t| tree.name(t).is_some_and(|n| names.contains(n)))
        {
            for n in tree.walk(value) {
                if matches!(tree.kind(n), Kind::Str(_)) {
                    out[n] = true;
                }
            }
        }
    }
}

/// `_call_args`: string constants passed to one of `calls` (first argument), or in the
/// object a method of that name is called on, also through a name.
fn call_args(tree: &Tree, calls: &[&str]) -> Vec<bool> {
    let mut out = vec![false; tree.nodes.len()];
    let mut names: HashSet<&str> = HashSet::new();
    for id in 0..tree.nodes.len() {
        let Kind::Call { func, args, .. } = tree.kind(id) else {
            continue;
        };
        if !call_name(tree, *func).is_some_and(|n| calls.contains(&n)) {
            continue;
        }
        let owner = match tree.kind(*func) {
            Kind::Attribute { value, .. } => Some(*value),
            _ => None,
        };
        for part in args.iter().take(1).copied().chain(owner) {
            for n in tree.walk(part) {
                match tree.kind(n) {
                    Kind::Str(_) => out[n] = true,
                    Kind::Name(name) => {
                        names.insert(name);
                    }
                    _ => {}
                }
            }
        }
    }
    bound_strings(tree, &names, &mut out);
    out
}

/// `_docstrings`: the docstring constants of modules, classes and functions.
fn docstrings(tree: &Tree) -> Vec<bool> {
    let mut out = vec![false; tree.nodes.len()];
    for node in &tree.nodes {
        let body = match &node.kind {
            Kind::Module { body }
            | Kind::ClassDef { body, .. }
            | Kind::FunctionDef { body, .. } => body,
            _ => continue,
        };
        if let Some(&first) = body.first()
            && let Kind::ExprStmt { value } = tree.kind(first)
            && matches!(tree.kind(*value), Kind::Str(_))
        {
            out[*value] = true;
        }
    }
    out
}

/// `_literal`: a value written in the source, as `ast.literal_eval` accepts it.
pub(super) fn literal(tree: &Tree, e: Option<Id>) -> bool {
    e.is_none_or(|e| convert(tree, e))
}

fn number(tree: &Tree, e: Id) -> Option<Num> {
    match tree.kind(e) {
        Kind::Num(n) => Some(*n),
        _ => None,
    }
}

fn signed_number(tree: &Tree, e: Id) -> Option<Num> {
    match tree.kind(e) {
        Kind::Unary {
            sign: true,
            operand,
        } => number(tree, *operand),
        _ => number(tree, e),
    }
}

fn convert(tree: &Tree, e: Id) -> bool {
    match tree.kind(e) {
        Kind::Str(_) | Kind::Num(_) | Kind::Constant => true,
        Kind::Tuple(items) | Kind::List(items) => items.iter().all(|&i| convert(tree, i)),
        Kind::Set(items) => items.iter().all(|&i| convert(tree, i) && hashable(tree, i)),
        Kind::Call {
            func,
            args,
            keywords,
        } if args.is_empty() && *keywords == 0 && tree.name(*func) == Some("set") => true,
        Kind::Dict { keys, values } => {
            keys.iter()
                .all(|k| k.is_some_and(|k| convert(tree, k) && hashable(tree, k)))
                && values.iter().all(|&v| convert(tree, v))
        }
        Kind::BinOp {
            add_sub: true,
            left,
            right,
        } => {
            matches!(signed_number(tree, *left), Some(Num::Int | Num::Float))
                && number(tree, *right) == Some(Num::Complex)
        }
        _ => signed_number(tree, e).is_some(),
    }
}

/// Whether the value `literal_eval` makes of `e` is hashable.
fn hashable(tree: &Tree, e: Id) -> bool {
    match tree.kind(e) {
        Kind::Tuple(items) => items.iter().all(|&i| hashable(tree, i)),
        Kind::List(_) | Kind::Set(_) | Kind::Dict { .. } | Kind::Call { .. } => false,
        _ => true,
    }
}

/// `_python_hits`: the rules for one parsed file.
pub(super) fn python_hits(tree: &Tree, cx: &Context<'_>) -> Vec<Hit> {
    let product = cx.product;
    let mut hits = Vec::new();
    let node_hit = |hits: &mut Vec<Hit>, key: &'static str, id: Id| {
        let n = &tree.nodes[id];
        hits.push(Hit {
            key,
            line: n.line,
            end: n.end.max(n.line),
        });
    };
    let none = Vec::new();
    let (lookups, reads, probes, listings, docs) = if product {
        (
            lookup_strings(tree, LOOKUP_CALLS, false, false),
            lookup_strings(tree, READ_CALLS, true, false),
            lookup_strings(tree, PROBE_CALLS, true, true),
            call_args(tree, LISTING_CALLS),
            docstrings(tree),
        )
    } else {
        (none.clone(), none.clone(), none.clone(), none.clone(), none)
    };
    let marked = |set: &[bool], id: Id| set.get(id).copied().unwrap_or(false);
    let repo_rules = (!product || cx.imports_product).then_some(cx.local);
    let mut roots: HashSet<&str> = RUNNER_MODULES.iter().copied().collect();
    let mut sys_names: HashSet<&str> = HashSet::from(["sys"]);
    let mut modules_names: HashSet<&str> = HashSet::new();
    for node in &tree.nodes {
        match &node.kind {
            Kind::Import { names } => {
                for &a in names {
                    let Kind::Alias { name, asname } = tree.kind(a) else {
                        continue;
                    };
                    let root = name.split('.').next().unwrap_or("");
                    if RUNNER_MODULES.contains(&root) {
                        roots.insert(asname.as_deref().unwrap_or(root));
                    }
                    if &**name == "sys"
                        && let Some(asname) = asname
                    {
                        sys_names.insert(asname);
                    }
                }
            }
            Kind::ImportFrom {
                module: Some(module),
                names,
                level: 0,
            } => {
                let from_runner = RUNNER_MODULES.contains(&module.split('.').next().unwrap_or(""));
                for &a in names {
                    let Kind::Alias { name, asname } = tree.kind(a) else {
                        continue;
                    };
                    let bound = asname.as_deref().unwrap_or(name);
                    if from_runner && &**name != "*" {
                        roots.insert(bound);
                    }
                    if &**module == "sys" && &**name == "modules" {
                        modules_names.insert(bound);
                    }
                }
            }
            _ => {}
        }
    }
    let patched = |t: Id| -> bool {
        let mut stack = vec![t];
        while let Some(t) = stack.pop() {
            match tree.kind(t) {
                Kind::Tuple(items) | Kind::List(items) => stack.extend(items.iter().copied()),
                Kind::Starred(inner) => stack.push(*inner),
                Kind::Attribute { .. } | Kind::Subscript { .. }
                    if root_name(tree, t).is_some_and(|r| roots.contains(r)) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    };
    let is_sys_modules = |e: Id| -> bool {
        match tree.kind(e) {
            Kind::Name(n) => modules_names.contains(&**n),
            Kind::Attribute { value, attr } => {
                &**attr == "modules" && tree.name(*value).is_some_and(|n| sys_names.contains(n))
            }
            _ => false,
        }
    };
    let via_modules = |mut e: Id| -> bool {
        loop {
            match tree.kind(e) {
                Kind::Subscript { value, slice } => {
                    if is_sys_modules(*value) {
                        return tree.name(*slice) != Some("__name__");
                    }
                    e = *value;
                }
                Kind::Call { func, .. } => {
                    if call_name(tree, *func).is_some_and(|n| IMPORT_CALLS.contains(&n)) {
                        return true;
                    }
                    e = *func;
                }
                Kind::Attribute { value, .. } => e = *value,
                _ => return false,
            }
        }
    };
    let local_entry = |t: Id| -> bool {
        let Some(rules) = repo_rules else {
            return false;
        };
        let Kind::Subscript { value, slice } = tree.kind(t) else {
            return false;
        };
        is_sys_modules(*value)
            && tree
                .str_value(*slice)
                .is_some_and(|key| rules.contains(key.split('.').next().unwrap_or("")))
    };
    let through = |t: Id, deleting: bool| -> bool {
        let mut stack = vec![t];
        while let Some(t) = stack.pop() {
            match tree.kind(t) {
                Kind::Tuple(items) | Kind::List(items) => stack.extend(items.iter().copied()),
                Kind::Starred(inner) => stack.push(*inner),
                kind => {
                    if let Kind::Attribute { value, .. } | Kind::Subscript { value, .. } = kind
                        && via_modules(*value)
                    {
                        return true;
                    }
                    if !deleting && local_entry(t) {
                        return true;
                    }
                }
            }
        }
        false
    };
    for id in 0..tree.nodes.len() {
        let node = &tree.nodes[id];
        match &node.kind {
            Kind::FunctionDef { name, .. } => {
                if name.starts_with("pytest_") && (product || &**name != "pytest_generate_tests") {
                    hits.push(Hit {
                        key: "hook",
                        line: node.line,
                        end: node.line,
                    });
                }
            }
            Kind::Assign { targets, .. } | Kind::Delete { targets } => {
                let deleting = matches!(node.kind, Kind::Delete { .. });
                if targets.iter().any(|&t| patched(t)) {
                    node_hit(&mut hits, "patch", id);
                }
                if targets.iter().any(|&t| through(t, deleting)) {
                    node_hit(&mut hits, "through", id);
                }
            }
            Kind::AugAssign { target, .. } | Kind::AnnAssign { target, .. } => {
                if patched(*target) {
                    node_hit(&mut hits, "patch", id);
                }
                if through(*target, false) {
                    node_hit(&mut hits, "through", id);
                }
            }
            Kind::Call { func, args, .. } => {
                if matches!(tree.name(*func), Some("setattr" | "delattr"))
                    && let Some(&first) = args.first()
                {
                    if root_name(tree, first).is_some_and(|r| roots.contains(r)) {
                        node_hit(&mut hits, "patch", id);
                    }
                    if via_modules(first) {
                        node_hit(&mut hits, "through", id);
                    }
                }
            }
            Kind::Name(n) if &**n == "pytest_plugins" => node_hit(&mut hits, "plugins", id),
            Kind::Str(value) => {
                if value == "pytest_plugins" {
                    node_hit(&mut hits, "plugins", id);
                } else if product
                    && (runner_string(value)
                        || (marked(&lookups, id) && dotted_under(value, "pytest")))
                {
                    node_hit(&mut hits, "runs_under", id);
                } else if !product && runner_internal(value) {
                    node_hit(&mut hits, "internal_name", id);
                }
                if product
                    && !marked(&docs, id)
                    && names_junit_output(
                        value,
                        marked(&reads, id),
                        marked(&probes, id),
                        marked(&listings, id),
                    )
                {
                    node_hit(&mut hits, "junit", id);
                }
            }
            _ => {}
        }
        if !product {
            continue;
        }
        match &node.kind {
            Kind::Import { names } => {
                for &a in names {
                    let Kind::Alias { name, .. } = tree.kind(a) else {
                        continue;
                    };
                    if let Some(key) = import_key(name.split('.').next().unwrap_or("")) {
                        node_hit(&mut hits, key, a);
                    }
                    if name.split('.').any(test_module) {
                        node_hit(&mut hits, "test_import", a);
                    }
                }
            }
            Kind::ImportFrom {
                module,
                names,
                level,
            } => {
                let head_end = names.first().map_or(node.line, |&a| tree.nodes[a].line);
                let span = |key| Hit {
                    key,
                    line: node.line,
                    end: head_end.max(node.line),
                };
                let parts: Vec<&str> = module
                    .as_deref()
                    .map_or_else(Vec::new, |m| m.split('.').collect());
                if *level == 0
                    && let Some(key) = parts.first().and_then(|p| import_key(p))
                {
                    hits.push(span(key));
                }
                if parts.iter().any(|p| test_module(p)) {
                    hits.push(span("test_import"));
                }
                for &a in names {
                    if let Kind::Alias { name, .. } = tree.kind(a)
                        && test_module_name(name)
                    {
                        node_hit(&mut hits, "test_import", a);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(rules) = repo_rules
        && !rules.is_empty()
    {
        let index = if product { cx.index } else { None };
        hits.extend(index::local_patch_hits(tree, rules, index, cx.path));
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_reference_patterns() {
        for (part, want) in [
            ("tests", true),
            ("test_x", true),
            ("x_test", true),
            ("test_", false),
            ("_test", false),
            ("contest", false),
            ("test_\u{e9}", true),
            ("test_\u{300}", false),
        ] {
            assert_eq!(test_module(part), want, "{part:?}");
        }
        assert!(runner_string("PYTEST_ADDOPTS"));
        assert!(!runner_string("PYTEST_"));
        assert!(runner_string("_pytest.python"));
        assert!(!runner_string("_pytest."));
        assert!(!runner_string("_pytest.a\nb"));
        assert!(!runner_internal("_pytestx"));
    }

    #[test]
    fn folds_case_as_python_does_for_the_junit_words() {
        assert!(names_junit_output("--JUNITXML=", true, false, false));
        assert!(names_junit_output("--juni\u{1e97}", true, false, false));
        assert!(!names_junit_output("--juni\u{1e97}xml", false, true, false));
        assert!(names_junit_output("/out/x.XML-junit", false, false, false));
        assert!(names_junit_output("/out/*.xml", false, false, false));
        assert!(!names_junit_output("/out/results", false, false, false));
        assert!(names_junit_output("/out", false, false, true));
        assert!(!names_junit_output("/outx", false, false, true));
        assert!(names_junit_output("x junit-xml", false, true, false));
        assert!(!names_junit_output("junitxml", true, false, false));
    }

    #[test]
    fn evaluates_literals_as_ast_literal_eval_does() {
        // Answers of CPython 3.13 `ast.literal_eval` for each expression.
        for (text, want) in [
            ("set()", true),
            ("set(x=1)", false),
            ("set(1)", false),
            ("frozenset()", false),
            ("{1: 2}", true),
            ("{[1]: 2}", false),
            ("{(1, [2]): 3}", false),
            ("{(1, 2): 3}", true),
            ("{None: 1}", true),
            ("{**a}", false),
            ("{1: set()}", true),
            ("{set(): 1}", false),
            ("{1, [2]}", false),
            ("{1, (2,)}", true),
            ("{1, set()}", false),
            ("[1, (2, {3})]", true),
            ("(1, 2.5, \"s\")", true),
            ("-1", true),
            ("+1.5", true),
            ("-(1)", true),
            ("--1", false),
            ("-True", false),
            ("1+2j", true),
            ("1-2j", true),
            ("-1.5-2j", true),
            ("1+2", false),
            ("1j+1", false),
            ("b'x'", true),
            ("...", true),
            ("None", true),
            ("x", false),
            ("f'x'", false),
        ] {
            let source = format!("x = {text}\n");
            let module = super::super::source::parse(&source).unwrap();
            let tree = super::super::tree::build(&module, &source).unwrap();
            let Kind::Assign { value, .. } = tree.kind(tree.body()[0]) else {
                panic!("{text}")
            };
            assert_eq!(literal(&tree, Some(*value)), want, "{text}");
        }
    }
}
