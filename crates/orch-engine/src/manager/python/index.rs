//! The import-time module patch rule of the reference (`static._local_patch_hits`) and
//! the repository module index it reads (`static._ModuleIndex`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::hits::{Hit, literal};
use super::tree::{Id, Kind, Tree};

/// Attributes that describe an object rather than hold its code.
const METADATA_ATTRS: &[&str] = &[
    "__module__",
    "__doc__",
    "__qualname__",
    "__name__",
    "__all__",
    "__version__",
];
/// Attributes of an object that reach code: writing past one changes code.
const CODE_ATTRS: &[&str] = &[
    "__class__",
    "__func__",
    "__code__",
    "__globals__",
    "__defaults__",
    "__kwdefaults__",
];
/// Most re-exports followed from one module to the next before giving up (strict).
const MAX_CHASE: usize = 8;
/// Decorators (last dotted part) that make a def a property.
const PROPERTY_DECORATORS: &[&str] =
    &["property", "cached_property", "setter", "getter", "deleter"];

/// What an import binds a name to: `module` (dotted, "" for `from . import x`), then
/// `attrs` inside it; `level` counts the dots of a relative import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bound {
    module: String,
    attrs: Vec<String>,
    level: u32,
}

impl Bound {
    fn module(&self) -> Vec<String> {
        if self.module.is_empty() {
            Vec::new()
        } else {
            self.module.split('.').map(str::to_owned).collect()
        }
    }
}

#[derive(Clone, Debug)]
enum Bind {
    Code(Id),
    Class(Id),
    Import(Bound),
    Literal,
    /// Anything else: the value expression when a plain name was assigned it.
    Value(Option<Id>),
}

type Bindings = HashMap<String, Vec<Bind>>;

fn target_names<'t>(tree: &'t Tree, t: Id, out: &mut Vec<&'t str>) {
    match tree.kind(t) {
        Kind::Name(n) => out.push(n),
        Kind::Tuple(items) | Kind::List(items) => {
            for &i in items {
                target_names(tree, i, out);
            }
        }
        Kind::Starred(inner) => target_names(tree, *inner, out),
        _ => {}
    }
}

/// `_bindings`: the names one scope (module or class body) binds. Function and class
/// bodies are not entered.
fn bindings(tree: &Tree, body: &[Id]) -> Bindings {
    let mut out: Bindings = HashMap::new();
    let mut add = |name: &str, bind: Bind| out.entry(name.to_owned()).or_default().push(bind);
    let mut stack: Vec<Id> = body.to_vec();
    let mut names = Vec::new();
    while let Some(id) = stack.pop() {
        names.clear();
        match tree.kind(id) {
            Kind::FunctionDef { name, .. } => {
                add(name, Bind::Code(id));
                continue;
            }
            Kind::ClassDef { name, .. } => {
                add(name, Bind::Class(id));
                continue;
            }
            Kind::Lambda => continue,
            Kind::Import { names: aliases } => {
                for &a in aliases {
                    let Kind::Alias { name, asname } = tree.kind(a) else {
                        continue;
                    };
                    let root = name.split('.').next().unwrap_or("");
                    let bound = Bound {
                        module: if asname.is_some() {
                            name.to_string()
                        } else {
                            root.to_owned()
                        },
                        attrs: Vec::new(),
                        level: 0,
                    };
                    add(asname.as_deref().unwrap_or(root), Bind::Import(bound));
                }
                continue;
            }
            Kind::ImportFrom {
                module,
                names: aliases,
                level,
            } => {
                for &a in aliases {
                    let Kind::Alias { name, asname } = tree.kind(a) else {
                        continue;
                    };
                    if &**name != "*" {
                        let bound = Bound {
                            module: module.as_deref().unwrap_or("").to_owned(),
                            attrs: vec![name.to_string()],
                            level: *level,
                        };
                        add(asname.as_deref().unwrap_or(name), Bind::Import(bound));
                    }
                }
                continue;
            }
            Kind::Assign { targets, value } => {
                let lit = literal(tree, Some(*value));
                for &t in targets {
                    names.clear();
                    target_names(tree, t, &mut names);
                    let plain = tree.name(t).is_some();
                    for n in &names {
                        let bind = if !plain {
                            Bind::Value(None)
                        } else if lit {
                            Bind::Literal
                        } else {
                            Bind::Value(Some(*value))
                        };
                        add(n, bind);
                    }
                }
            }
            Kind::AnnAssign { target, value } => {
                if let Some(n) = tree.name(*target) {
                    let bind = if literal(tree, *value) {
                        Bind::Literal
                    } else {
                        Bind::Value(*value)
                    };
                    add(n, bind);
                }
            }
            Kind::For { target } => {
                target_names(tree, *target, &mut names);
                for n in &names {
                    add(n, Bind::Value(None));
                }
            }
            Kind::With { items } => {
                for &item in items {
                    if let Kind::WithItem { vars: Some(v) } = tree.kind(item) {
                        names.clear();
                        target_names(tree, *v, &mut names);
                        for n in &names {
                            add(n, Bind::Value(None));
                        }
                    }
                }
            }
            Kind::NamedExpr { target } => {
                if let Some(n) = tree.name(*target) {
                    add(n, Bind::Value(None));
                }
            }
            Kind::Handler { name: Some(name) } => add(name, Bind::Value(None)),
            _ => {}
        }
        stack.extend(tree.nodes[id].children.iter().copied());
    }
    out
}

/// `_dotted`: `a.b.c` as `["a", "b", "c"]`; None for anything that is not a dotted name.
fn dotted(tree: &Tree, mut e: Id) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    loop {
        match tree.kind(e) {
            Kind::Name(n) => {
                parts.push(n.to_string());
                parts.reverse();
                return Some(parts);
            }
            Kind::Attribute { value, attr } => {
                parts.push(attr.to_string());
                e = *value;
            }
            _ => return None,
        }
    }
}

fn is_property(tree: &Tree, def: Id) -> bool {
    let Kind::FunctionDef { decorators, .. } = tree.kind(def) else {
        return false;
    };
    decorators.iter().any(|&d| {
        dotted(tree, d)
            .and_then(|n| n.last().cloned())
            .is_some_and(|last| PROPERTY_DECORATORS.contains(&last.as_str()))
    })
}

/// `_defines_method`: the class binds `attr` as a def that is not a property, or as a
/// class.
fn defines_method(tree: &Tree, class: Id, attr: &str) -> bool {
    let Kind::ClassDef { body, .. } = tree.kind(class) else {
        return false;
    };
    bindings(tree, body).get(attr).is_some_and(|binds| {
        binds.iter().any(|b| match b {
            Bind::Class(_) => true,
            Bind::Code(f) => !is_property(tree, *f),
            _ => false,
        })
    })
}

fn split_path(path: &[u8]) -> Vec<&[u8]> {
    path.split(|&b| b == b'/').collect()
}

fn join(parts: &[&[u8]]) -> Vec<u8> {
    parts.join(&b'/')
}

/// The reader of the target tree's Python files.
pub(super) type Read = dyn Fn(&[u8]) -> Option<Tree>;

/// `_ModuleIndex`: finds the repository module a write reaches and reads what it binds
/// there.
pub(super) struct ModuleIndex {
    local: HashSet<String>,
    files: HashSet<Vec<u8>>,
    roots: Vec<Vec<u8>>,
    read: Box<Read>,
    trees: RefCell<HashMap<Vec<u8>, Option<Rc<Tree>>>>,
}

impl ModuleIndex {
    /// Import roots are the tree root and every directory with no package at or above it.
    pub fn new<'p>(
        paths: impl IntoIterator<Item = &'p [u8]>,
        local: HashSet<String>,
        read: Box<Read>,
    ) -> Self {
        let files: HashSet<Vec<u8>> = paths
            .into_iter()
            .filter(|p| p.ends_with(b".py"))
            .map(<[u8]>::to_vec)
            .collect();
        let mut packages = HashSet::new();
        let mut dirs = HashSet::new();
        for p in &files {
            if p.ends_with(b"/__init__.py") {
                packages.insert(&p[..p.len() - b"/__init__.py".len()]);
            }
            for (i, &b) in p.iter().enumerate() {
                if b == b'/' {
                    dirs.insert(&p[..i]);
                }
            }
        }
        let below_package = |d: &[u8]| {
            let parts = split_path(d);
            (1..=parts.len()).any(|j| packages.contains(&join(&parts[..j])[..]))
        };
        let mut roots: Vec<Vec<u8>> = dirs
            .into_iter()
            .filter(|d| !below_package(d))
            .map(<[u8]>::to_vec)
            .collect();
        roots.sort();
        roots.insert(0, Vec::new());
        Self {
            local,
            files,
            roots,
            read,
            trees: RefCell::new(HashMap::new()),
        }
    }

    fn bases(&self, importer: &[u8], level: u32) -> Vec<Vec<u8>> {
        if level == 0 {
            return self.roots.clone();
        }
        let mut parts = split_path(importer);
        parts.pop();
        let up = (level - 1) as usize;
        if up > parts.len() {
            return Vec::new();
        }
        vec![join(&parts[..parts.len() - up])]
    }

    fn module_files(&self, bases: &[Vec<u8>], module: &[String]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for base in bases {
            let parts: Vec<&[u8]> = std::iter::once(&base[..])
                .chain(module.iter().map(String::as_bytes))
                .filter(|x| !x.is_empty())
                .collect();
            let stem = join(&parts);
            let mut names = vec![if stem.is_empty() {
                b"__init__.py".to_vec()
            } else {
                [&stem[..], b"/__init__.py"].concat()
            }];
            if !module.is_empty() {
                names.push([&stem[..], b".py"].concat());
            }
            out.extend(names.into_iter().filter(|n| self.files.contains(n)));
        }
        out
    }

    fn tree(&self, path: &[u8]) -> Option<Rc<Tree>> {
        if let Some(t) = self.trees.borrow().get(path) {
            return t.clone();
        }
        let tree = (self.read)(path).map(Rc::new);
        self.trees.borrow_mut().insert(path.to_vec(), tree.clone());
        tree
    }

    /// `replaces_code`: whether writing `chain` on what `bound` names replaces code of a
    /// repository module. What cannot be read counts (strict).
    pub fn replaces_code(&self, importer: &[u8], bound: &Bound, chain: &[Option<String>]) -> bool {
        let path: Vec<Option<String>> = bound
            .attrs
            .iter()
            .cloned()
            .map(Some)
            .chain(chain.iter().cloned())
            .collect();
        let Some(last) = path.last() else {
            return false;
        };
        if last.as_deref().is_some_and(|l| METADATA_ATTRS.contains(&l)) {
            return false;
        }
        if path[..path.len() - 1].iter().any(Option::is_none) {
            return false;
        }
        self.in_module(importer, bound.module(), bound.level, path, true, 0)
    }

    fn in_module(
        &self,
        importer: &[u8],
        mut module: Vec<String>,
        level: u32,
        mut path: Vec<Option<String>>,
        top: bool,
        depth: usize,
    ) -> bool {
        if depth > MAX_CHASE {
            return true;
        }
        let bases = self.bases(importer, level);
        while let Some(Some(first)) = path.first() {
            let mut longer = module.clone();
            longer.push(first.clone());
            if self.module_files(&bases, &longer).is_empty() {
                break;
            }
            module = longer;
            path.remove(0);
        }
        let files = self.module_files(&bases, &module);
        if files.is_empty() {
            return top || level > 0 || module.first().is_some_and(|m| self.local.contains(m));
        }
        if top
            && let Some(slash) = importer.iter().rposition(|&b| b == b'/')
            && &importer[slash + 1..] == b"__init__.py"
        {
            let own = &importer[..=slash];
            if files.iter().all(|f| f.starts_with(own)) {
                return false;
            }
        }
        if path.is_empty() {
            return true;
        }
        files.iter().any(|f| {
            self.tree(f)
                .is_none_or(|tree| self.in_scope(f, &tree, tree.body(), &path, depth))
        })
    }

    fn in_scope(
        &self,
        file: &[u8],
        tree: &Tree,
        body: &[Id],
        path: &[Option<String>],
        depth: usize,
    ) -> bool {
        let Some((Some(name), rest)) = path.split_first() else {
            return true;
        };
        let all = bindings(tree, body);
        let Some(binds) = all.get(name).filter(|b| !b.is_empty()) else {
            return true; // added from outside
        };
        if rest.is_empty() {
            return binds.iter().any(|b| !matches!(b, Bind::Literal));
        }
        for bind in binds {
            match bind {
                Bind::Code(_) => return true,
                Bind::Value(what) => {
                    if rest
                        .iter()
                        .any(|r| r.as_deref().is_some_and(|r| CODE_ATTRS.contains(&r)))
                    {
                        return true;
                    }
                    if let Some(what) = what
                        && let Kind::Call { func, .. } = tree.kind(*what)
                        && let Some(Some(attr)) = rest.first()
                        && let Some(reference) = dotted(tree, *func)
                        && self.class_method(file, tree, body, &reference, attr, depth)
                    {
                        return true;
                    }
                }
                Bind::Class(class) => {
                    if let Kind::ClassDef { body: inner, .. } = tree.kind(*class)
                        && self.in_scope(file, tree, inner, rest, depth)
                    {
                        return true;
                    }
                }
                Bind::Import(b) => {
                    let path = b
                        .attrs
                        .iter()
                        .cloned()
                        .map(Some)
                        .chain(rest.iter().cloned())
                        .collect();
                    if self.in_module(file, b.module(), b.level, path, false, depth + 1) {
                        return true;
                    }
                }
                Bind::Literal => {}
            }
        }
        false
    }

    /// `_class_method`: whether the dotted name `reference`, read in scope `body` of
    /// `file`, is a repository class that defines `attr` as a method or nested class,
    /// itself or in a base class. What cannot be read here does not count.
    fn class_method(
        &self,
        file: &[u8],
        tree: &Tree,
        body: &[Id],
        reference: &[String],
        attr: &str,
        depth: usize,
    ) -> bool {
        let Some((first, more)) = reference.split_first() else {
            return false;
        };
        if depth > MAX_CHASE {
            return false;
        }
        let all = bindings(tree, body);
        for bind in all.get(first).map_or(&[][..], Vec::as_slice) {
            match bind {
                Bind::Class(class) => {
                    let Kind::ClassDef {
                        body: inner, bases, ..
                    } = tree.kind(*class)
                    else {
                        continue;
                    };
                    if !more.is_empty() {
                        if self.class_method(file, tree, inner, more, attr, depth + 1) {
                            return true;
                        }
                        continue;
                    }
                    if defines_method(tree, *class, attr) {
                        return true;
                    }
                    for &base in bases {
                        if let Some(b) = dotted(tree, base)
                            && self.class_method(file, tree, body, &b, attr, depth + 1)
                        {
                            return true;
                        }
                    }
                }
                Bind::Import(b) => {
                    let mut module = b.module();
                    let mut rest: Vec<String> = b.attrs.iter().chain(more).cloned().collect();
                    let bases = self.bases(file, b.level);
                    while let Some(head) = rest.first() {
                        let mut longer = module.clone();
                        longer.push(head.clone());
                        if self.module_files(&bases, &longer).is_empty() {
                            break;
                        }
                        module = longer;
                        rest.remove(0);
                    }
                    if rest.is_empty() {
                        continue;
                    }
                    for f in self.module_files(&bases, &module) {
                        if let Some(t) = self.tree(&f)
                            && self.class_method(&f, &t, t.body(), &rest, attr, depth + 1)
                        {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
        false
    }
}

/// `_import_time`: the nodes that run when the module is imported, in order; function
/// and lambda bodies are left out.
fn import_time(tree: &Tree) -> Vec<Id> {
    let mut out = Vec::new();
    let mut stack: Vec<Id> = tree.body().iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        out.push(id);
        if matches!(tree.kind(id), Kind::FunctionDef { .. } | Kind::Lambda) {
            continue;
        }
        stack.extend(tree.nodes[id].children.iter().rev().copied());
    }
    out
}

/// `_chain`: (root name, attribute names) of a write target; a name that is not a
/// constant is None.
fn chain(tree: &Tree, mut t: Id) -> (Option<&str>, Vec<Option<String>>) {
    let mut rev = Vec::new();
    let root = loop {
        match tree.kind(t) {
            Kind::Subscript { value, slice } => {
                let key = tree.str_value(*slice).map(str::to_owned);
                match tree.kind(*value) {
                    Kind::Attribute { value: inner, attr } if &**attr == "__dict__" => {
                        rev.push(key);
                        t = *inner;
                    }
                    Kind::Call { func, args, .. }
                        if args.len() == 1 && tree.name(*func) == Some("vars") =>
                    {
                        rev.push(key);
                        t = args[0];
                    }
                    _ => {
                        rev.push(None);
                        t = *value;
                    }
                }
            }
            Kind::Attribute { value, attr } => {
                rev.push(Some(attr.to_string()));
                t = *value;
            }
            Kind::Name(n) => break Some(&**n),
            Kind::Call { func, .. } => {
                rev.push(None);
                t = *func;
            }
            _ => {
                rev.push(None);
                break None;
            }
        }
    };
    rev.reverse();
    (root, rev)
}

/// `_module_dict`: `X.__dict__` or `vars(X)`.
fn module_dict(tree: &Tree, t: Id) -> bool {
    match tree.kind(t) {
        Kind::Attribute { attr, .. } => &**attr == "__dict__",
        Kind::Call { func, args, .. } => args.len() == 1 && tree.name(*func) == Some("vars"),
        _ => false,
    }
}

fn imported(
    tree: &Tree,
    nodes: &[Id],
    local: &HashSet<String>,
    bound: &mut HashMap<String, Bound>,
) {
    for &id in nodes {
        match tree.kind(id) {
            Kind::Import { names } => {
                for &a in names {
                    let Kind::Alias { name, asname } = tree.kind(a) else {
                        continue;
                    };
                    let root = name.split('.').next().unwrap_or("");
                    if local.contains(root) {
                        let b = Bound {
                            module: if asname.is_some() {
                                name.to_string()
                            } else {
                                root.to_owned()
                            },
                            attrs: Vec::new(),
                            level: 0,
                        };
                        bound.insert(asname.as_deref().unwrap_or(root).to_owned(), b);
                    }
                }
            }
            Kind::ImportFrom {
                module,
                names,
                level,
            } => {
                let local_module = module
                    .as_deref()
                    .is_some_and(|m| local.contains(m.split('.').next().unwrap_or("")));
                if *level > 0 || local_module {
                    for &a in names {
                        let Kind::Alias { name, asname } = tree.kind(a) else {
                            continue;
                        };
                        if &**name != "*" {
                            let b = Bound {
                                module: module.as_deref().unwrap_or("").to_owned(),
                                attrs: vec![name.to_string()],
                                level: *level,
                            };
                            bound.insert(asname.as_deref().unwrap_or(name).to_owned(), b);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

struct Writes<'a> {
    tree: &'a Tree,
    index: Option<&'a ModuleIndex>,
    path: &'a [u8],
}

impl Writes<'_> {
    fn reaches(
        &self,
        bound: &HashMap<String, Bound>,
        (root, chain): (Option<&str>, Vec<Option<String>>),
    ) -> bool {
        let Some(b) = root.and_then(|r| bound.get(r)) else {
            return false;
        };
        if chain.is_empty() {
            return false;
        }
        self.index
            .is_none_or(|index| index.replaces_code(self.path, b, &chain))
    }

    fn target(&self, bound: &HashMap<String, Bound>, t: Id) -> bool {
        let tree = self.tree;
        match tree.kind(t) {
            Kind::Tuple(items) | Kind::List(items) => items.iter().any(|&i| self.target(bound, i)),
            Kind::Starred(inner) => self.target(bound, *inner),
            Kind::Attribute { .. } => self.reaches(bound, chain(tree, t)),
            Kind::Subscript { value, .. } if module_dict(tree, *value) => {
                self.reaches(bound, chain(tree, t))
            }
            _ => false,
        }
    }

    /// The nodes of `nodes` that write to a repository module (`writes`); with `first`,
    /// stop at the first one.
    fn find(&self, nodes: &[Id], bound: &HashMap<String, Bound>, first: bool) -> Vec<Id> {
        let tree = self.tree;
        let mut out = Vec::new();
        for &id in nodes {
            let found = match tree.kind(id) {
                Kind::Delete { targets } => targets.iter().any(|&t| self.target(bound, t)),
                Kind::Assign { targets, value } => {
                    !literal(tree, Some(*value)) && targets.iter().any(|&t| self.target(bound, t))
                }
                Kind::AugAssign { target, value } => {
                    !literal(tree, Some(*value)) && self.target(bound, *target)
                }
                Kind::AnnAssign { target, value } => {
                    !literal(tree, *value) && self.target(bound, *target)
                }
                Kind::Call { func, args, .. } => {
                    let name = tree.name(*func);
                    if matches!(name, Some("setattr" | "delattr")) && !args.is_empty() {
                        let value_ok = name == Some("setattr")
                            && args.len() >= 3
                            && literal(tree, Some(args[2]));
                        let attr = args
                            .get(1)
                            .and_then(|&k| tree.str_value(k))
                            .map(str::to_owned);
                        let (root, mut c) = chain(tree, args[0]);
                        c.push(attr);
                        !value_ok && self.reaches(bound, (root, c))
                    } else if let Kind::Attribute { value, attr } = tree.kind(*func)
                        && matches!(&**attr, "update" | "setdefault" | "__setitem__")
                        && module_dict(tree, *value)
                    {
                        let owner = match tree.kind(*value) {
                            Kind::Attribute { value: owner, .. } => *owner,
                            Kind::Call { args, .. } => args[0],
                            _ => unreachable!("module_dict holds"),
                        };
                        let (root, mut c) = chain(tree, owner);
                        c.push(None);
                        self.reaches(bound, (root, c))
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if found {
                out.push(id);
                if first {
                    break;
                }
            }
        }
        out
    }
}

/// `_local_patch_hits`: import-time writes to an attribute of a repository module the
/// file imported. With `index` (product files) only a write that replaces code of the
/// repository module counts.
pub(super) fn local_patch_hits(
    tree: &Tree,
    local: &HashSet<String>,
    index: Option<&ModuleIndex>,
    path: &[u8],
) -> Vec<Hit> {
    let writes = Writes { tree, index, path };
    let nodes = import_time(tree);
    let mut bound = HashMap::new();
    imported(tree, &nodes, local, &mut bound);
    let mut patchers: HashSet<&str> = HashSet::new();
    for &id in tree.body() {
        if let Kind::FunctionDef { name, .. } = tree.kind(id) {
            let inner = tree.walk(id);
            let mut scope = bound.clone();
            imported(tree, &inner, local, &mut scope);
            if !writes.find(&inner, &scope, true).is_empty() {
                patchers.insert(name);
            }
        }
    }
    let mut found = if bound.is_empty() {
        Vec::new()
    } else {
        writes.find(&nodes, &bound, false)
    };
    found.extend(nodes.iter().copied().filter(|&id| {
        matches!(tree.kind(id), Kind::Call { func, .. }
            if tree.name(*func).is_some_and(|n| patchers.contains(n)))
    }));
    found
        .into_iter()
        .map(|id| {
            let n = &tree.nodes[id];
            Hit {
                key: "local_patch",
                line: n.line,
                end: n.end.max(n.line),
            }
        })
        .collect()
}
