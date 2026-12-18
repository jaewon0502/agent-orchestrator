//! A Python-shaped view of Ruff's syntax tree: one node for each node of Python's own
//! `ast` module that the checks look at, numbered so that a set of nodes stands in for
//! the reference's sets of `id(node)`. String constants inside f-strings are made the way
//! Python 3.12+ makes them: adjacent literal pieces merge across implicitly concatenated
//! parts, a `{x=}` adds its source text, and an empty piece is left out.

use std::collections::{HashMap, VecDeque};

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{
    self as ast, CmpOp, Expr, InterpolatedStringElement, Number, Operator, Stmt, UnaryOp,
};
use ruff_text_size::{Ranged, TextLen, TextRange, TextSize};

pub(super) type Id = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Num {
    Int,
    Float,
    Complex,
}

#[derive(Debug)]
pub(super) enum Kind {
    Module {
        body: Vec<Id>,
    },
    FunctionDef {
        name: Box<str>,
        decorators: Vec<Id>,
        body: Vec<Id>,
    },
    ClassDef {
        name: Box<str>,
        bases: Vec<Id>,
        body: Vec<Id>,
    },
    Assign {
        targets: Vec<Id>,
        value: Id,
    },
    AugAssign {
        target: Id,
        value: Id,
    },
    AnnAssign {
        target: Id,
        value: Option<Id>,
    },
    Delete {
        targets: Vec<Id>,
    },
    Import {
        names: Vec<Id>,
    },
    ImportFrom {
        module: Option<Box<str>>,
        names: Vec<Id>,
        level: u32,
    },
    For {
        target: Id,
    },
    With {
        items: Vec<Id>,
    },
    WithItem {
        vars: Option<Id>,
    },
    /// An expression statement.
    ExprStmt {
        value: Id,
    },
    Handler {
        name: Option<Box<str>>,
    },
    Alias {
        name: Box<str>,
        asname: Option<Box<str>>,
    },
    Name(Box<str>),
    Attribute {
        value: Id,
        attr: Box<str>,
    },
    Subscript {
        value: Id,
        slice: Id,
    },
    Call {
        func: Id,
        args: Vec<Id>,
        keywords: usize,
    },
    /// `ops`: whether each operator is `in` or `not in`.
    Compare {
        left: Id,
        ops: Vec<bool>,
        comparators: Vec<Id>,
    },
    /// A string constant.
    Str(String),
    Num(Num),
    /// Any other constant: bytes, True, False, None, `...`.
    Constant,
    Tuple(Vec<Id>),
    List(Vec<Id>),
    Set(Vec<Id>),
    Dict {
        keys: Vec<Option<Id>>,
        values: Vec<Id>,
    },
    JoinedStr(Vec<Id>),
    /// A t-string (Python 3.14 `TemplateStr`).
    Template,
    /// A replacement field (`FormattedValue`, `Interpolation`).
    Formatted,
    Starred(Id),
    NamedExpr {
        target: Id,
    },
    Lambda,
    /// `sign`: the operator is `+` or `-`.
    Unary {
        sign: bool,
        operand: Id,
    },
    /// `add_sub`: the operator is `+` or `-`.
    BinOp {
        add_sub: bool,
        left: Id,
        right: Id,
    },
    Other,
}

#[derive(Debug)]
pub(super) struct Node {
    pub kind: Kind,
    /// Python's `lineno` and `end_lineno`.
    pub line: usize,
    pub end: usize,
    /// `ast.iter_child_nodes`, as far as the checks need it: every child statement,
    /// expression, alias, except handler and with item.
    pub children: Vec<Id>,
}

pub(super) struct Tree {
    pub nodes: Vec<Node>,
    pub root: Id,
}

impl Tree {
    pub fn kind(&self, id: Id) -> &Kind {
        &self.nodes[id].kind
    }

    /// `ast.walk(node)`: breadth first, children in field order.
    pub fn walk(&self, id: Id) -> Vec<Id> {
        let mut out = Vec::new();
        let mut queue = VecDeque::from([id]);
        while let Some(n) = queue.pop_front() {
            out.push(n);
            queue.extend(self.nodes[n].children.iter().copied());
        }
        out
    }

    pub fn body(&self) -> &[Id] {
        match self.kind(self.root) {
            Kind::Module { body } => body,
            _ => &[],
        }
    }

    pub fn str_value(&self, id: Id) -> Option<&str> {
        match self.kind(id) {
            Kind::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn name(&self, id: Id) -> Option<&str> {
        match self.kind(id) {
            Kind::Name(n) => Some(n),
            _ => None,
        }
    }
}

/// Line numbers as Python counts them: a line ends at "\r\n", "\r" or "\n".
pub(super) struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut starts = vec![0];
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' || (b == b'\r' && bytes.get(i + 1) != Some(&b'\n')) {
                starts.push(i + 1);
            }
        }
        Self { starts }
    }

    /// The 1-based line of byte `offset`.
    pub fn line(&self, offset: usize) -> usize {
        self.starts.partition_point(|&s| s <= offset)
    }
}

/// Build the view of `module`; None when an f-string nests replacement fields deeper
/// than Python allows in format specs ("f-string: expressions nested too deeply").
pub(super) fn build(module: &ast::ModModule, text: &str) -> Option<Tree> {
    let mut b = Builder {
        nodes: Vec::new(),
        text,
        lines: LineIndex::new(text),
        exprs: HashMap::new(),
        stmts: HashMap::new(),
        too_deep: false,
    };
    let body: Vec<Id> = module.body.iter().map(|s| b.stmt(s)).collect();
    let root = b.push(Kind::Module { body: body.clone() }, 1, 1, body);
    (!b.too_deep).then_some(Tree {
        nodes: b.nodes,
        root,
    })
}

enum Child<'a> {
    Stmt(&'a Stmt),
    Expr(&'a Expr),
    Alias(&'a ast::Alias),
    Handler(&'a ast::ExceptHandler),
    Item(&'a ast::WithItem),
    Case(&'a ast::MatchCase),
}

/// Collects a node's direct children; parameters, keywords, comprehensions, patterns,
/// decorators and type parameters are looked through. Only the depth of statements
/// matters to the order of `walk` that the checks depend on, so every node that holds
/// statements is kept: except handlers, match cases and (in `Builder::stmt`) the `If`
/// that Python makes of each `elif`.
#[derive(Default)]
struct Collect<'a> {
    out: Vec<Child<'a>>,
}

impl<'a> Visitor<'a> for Collect<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        self.out.push(Child::Stmt(stmt));
    }
    fn visit_expr(&mut self, expr: &'a Expr) {
        self.out.push(Child::Expr(expr));
    }
    fn visit_alias(&mut self, alias: &'a ast::Alias) {
        self.out.push(Child::Alias(alias));
    }
    fn visit_except_handler(&mut self, handler: &'a ast::ExceptHandler) {
        self.out.push(Child::Handler(handler));
    }
    fn visit_with_item(&mut self, item: &'a ast::WithItem) {
        self.out.push(Child::Item(item));
    }
    fn visit_match_case(&mut self, case: &'a ast::MatchCase) {
        self.out.push(Child::Case(case));
    }
}

struct Builder<'a> {
    nodes: Vec<Node>,
    text: &'a str,
    lines: LineIndex,
    exprs: HashMap<usize, Id>,
    stmts: HashMap<usize, Id>,
    too_deep: bool,
}

/// A literal piece of an f-string waiting to merge with its neighbours.
struct Piece {
    value: String,
    start: TextSize,
    end: TextSize,
}

impl<'a> Builder<'a> {
    fn push(&mut self, kind: Kind, line: usize, end: usize, children: Vec<Id>) -> Id {
        self.nodes.push(Node {
            kind,
            line,
            end,
            children,
        });
        self.nodes.len() - 1
    }

    fn lines_of(&self, range: TextRange) -> (usize, usize) {
        (
            self.lines.line(range.start().to_usize()),
            self.lines.line(range.end().to_usize()),
        )
    }

    fn e(&self, expr: &Expr) -> Id {
        self.exprs[&std::ptr::from_ref(expr).addr()]
    }

    fn s(&self, stmt: &Stmt) -> Id {
        self.stmts[&std::ptr::from_ref(stmt).addr()]
    }

    fn children(&mut self, found: Collect<'a>) -> Vec<Id> {
        found
            .out
            .into_iter()
            .map(|c| match c {
                Child::Stmt(s) => self.stmt(s),
                Child::Expr(e) => self.expr(e),
                Child::Alias(a) => self.alias(a),
                Child::Handler(h) => self.handler(h),
                Child::Item(w) => self.item(w),
                Child::Case(c) => {
                    let mut found = Collect::default();
                    visitor::walk_match_case(&mut found, c);
                    let children = self.children(found);
                    let (line, end) = self.lines_of(c.range);
                    self.push(Kind::Other, line, end, children)
                }
            })
            .collect()
    }

    fn alias(&mut self, a: &'a ast::Alias) -> Id {
        let (line, end) = self.lines_of(a.range);
        let kind = Kind::Alias {
            name: a.name.as_str().into(),
            asname: a.asname.as_ref().map(|n| n.as_str().into()),
        };
        self.push(kind, line, end, Vec::new())
    }

    fn handler(&mut self, h: &'a ast::ExceptHandler) -> Id {
        let mut found = Collect::default();
        visitor::walk_except_handler(&mut found, h);
        let children = self.children(found);
        let ast::ExceptHandler::ExceptHandler(h) = h;
        let (line, end) = self.lines_of(h.range);
        let kind = Kind::Handler {
            name: h.name.as_ref().map(|n| n.as_str().into()),
        };
        self.push(kind, line, end, children)
    }

    fn item(&mut self, w: &'a ast::WithItem) -> Id {
        let mut found = Collect::default();
        visitor::walk_with_item(&mut found, w);
        let children = self.children(found);
        let (line, end) = self.lines_of(w.range);
        let kind = Kind::WithItem {
            vars: w.optional_vars.as_deref().map(|v| self.e(v)),
        };
        self.push(kind, line, end, children)
    }

    /// The `orelse` of an `if` as Python has it: an `elif` is an `If` of its own.
    fn orelse(&mut self, clauses: &'a [ast::ElifElseClause]) -> Vec<Id> {
        let Some((first, rest)) = clauses.split_first() else {
            return Vec::new();
        };
        let mut found = Collect::default();
        found.visit_body(&first.body);
        let Some(test) = &first.test else {
            return self.children(found);
        };
        let mut children = vec![self.expr(test)];
        children.extend(self.children(found));
        children.extend(self.orelse(rest));
        let (line, end) = self.lines_of(first.range);
        vec![self.push(Kind::Other, line, end, children)]
    }

    fn stmt(&mut self, stmt: &'a Stmt) -> Id {
        let children = if let Stmt::If(i) = stmt {
            let mut found = Collect::default();
            found.visit_expr(&i.test);
            found.visit_body(&i.body);
            let mut children = self.children(found);
            children.extend(self.orelse(&i.elif_else_clauses));
            children
        } else {
            let mut found = Collect::default();
            visitor::walk_stmt(&mut found, stmt);
            self.children(found)
        };
        let body = |b: &Self, stmts: &[Stmt]| stmts.iter().map(|s| b.s(s)).collect::<Vec<_>>();
        let exprs = |b: &Self, es: &[Expr]| es.iter().map(|e| b.e(e)).collect::<Vec<_>>();
        let (mut line, end) = self.lines_of(stmt.range());
        let kind = match stmt {
            Stmt::FunctionDef(f) => {
                line = self.lines.line(self.def_start(f));
                Kind::FunctionDef {
                    name: f.name.as_str().into(),
                    decorators: f
                        .decorator_list
                        .iter()
                        .map(|d| self.e(&d.expression))
                        .collect(),
                    body: body(self, &f.body),
                }
            }
            Stmt::ClassDef(c) => Kind::ClassDef {
                name: c.name.as_str().into(),
                bases: c
                    .arguments
                    .as_deref()
                    .map_or_else(Vec::new, |a| exprs(self, &a.args)),
                body: body(self, &c.body),
            },
            Stmt::Assign(a) => Kind::Assign {
                targets: exprs(self, &a.targets),
                value: self.e(&a.value),
            },
            Stmt::AugAssign(a) => Kind::AugAssign {
                target: self.e(&a.target),
                value: self.e(&a.value),
            },
            Stmt::AnnAssign(a) => Kind::AnnAssign {
                target: self.e(&a.target),
                value: a.value.as_deref().map(|v| self.e(v)),
            },
            Stmt::Delete(d) => Kind::Delete {
                targets: exprs(self, &d.targets),
            },
            Stmt::Import(i) => Kind::Import {
                names: alias_ids(&children, i.names.len(), self),
            },
            Stmt::ImportFrom(i) => Kind::ImportFrom {
                module: i.module.as_ref().map(|m| m.as_str().into()),
                names: alias_ids(&children, i.names.len(), self),
                level: i.level,
            },
            Stmt::For(f) => Kind::For {
                target: self.e(&f.target),
            },
            Stmt::With(_) => Kind::With {
                items: children
                    .iter()
                    .copied()
                    .filter(|&c| matches!(self.nodes[c].kind, Kind::WithItem { .. }))
                    .collect(),
            },
            Stmt::Expr(e) => Kind::ExprStmt {
                value: self.e(&e.value),
            },
            _ => Kind::Other,
        };
        let id = self.push(kind, line, end, children);
        self.stmts.insert(std::ptr::from_ref(stmt).addr(), id);
        id
    }

    /// Where Python's `lineno` of a def points: the `def` (or `async`) keyword, after the
    /// decorators that Ruff's range starts with.
    fn def_start(&self, f: &ast::StmtFunctionDef) -> usize {
        let text = self.text.as_bytes();
        let back = |mut i: usize| loop {
            while i > 0 && matches!(text[i - 1], b' ' | b'\t' | b'\x0c') {
                i -= 1;
            }
            if i >= 3 && text[i - 3..i] == *b"\\\r\n" {
                i -= 3;
            } else if i >= 2 && text[i - 2] == b'\\' && matches!(text[i - 1], b'\n' | b'\r') {
                i -= 2;
            } else {
                return i;
            }
        };
        let fallback = f.range.start().to_usize();
        let i = back(f.name.range.start().to_usize());
        if i < 3 || text[i - 3..i] != *b"def" {
            return fallback;
        }
        let at = i - 3;
        if !f.is_async {
            return at;
        }
        let i = back(at);
        if i < 5 || text[i - 5..i] != *b"async" {
            return fallback;
        }
        i - 5
    }

    fn expr(&mut self, expr: &'a Expr) -> Id {
        let (line, end) = self.lines_of(expr.range());
        let (kind, children) = match expr {
            Expr::FString(f) => {
                let values = self.pieces(
                    f.value.iter().map(|p| match p {
                        ast::FStringPartRef::Literal(s) => Part::Literal(s),
                        ast::FStringPartRef::FString(f) => Part::Elements(&f.elements),
                    }),
                    0,
                );
                (Kind::JoinedStr(values.clone()), values)
            }
            Expr::TString(t) => {
                let values = self.pieces(t.value.iter().map(|t| Part::Elements(&t.elements)), 0);
                (Kind::Template, values)
            }
            _ => {
                let mut found = Collect::default();
                if !matches!(
                    expr,
                    Expr::StringLiteral(_) | Expr::BytesLiteral(_) | Expr::NumberLiteral(_)
                ) {
                    visitor::walk_expr(&mut found, expr);
                }
                let children = self.children(found);
                (self.expr_kind(expr), children)
            }
        };
        let id = self.push(kind, line, end, children);
        self.exprs.insert(std::ptr::from_ref(expr).addr(), id);
        id
    }

    fn expr_kind(&self, expr: &'a Expr) -> Kind {
        let exprs = |es: &[Expr]| es.iter().map(|e| self.e(e)).collect::<Vec<_>>();
        match expr {
            Expr::Name(n) => Kind::Name(n.id.as_str().into()),
            Expr::Attribute(a) => Kind::Attribute {
                value: self.e(&a.value),
                attr: a.attr.as_str().into(),
            },
            Expr::Subscript(s) => Kind::Subscript {
                value: self.e(&s.value),
                slice: self.e(&s.slice),
            },
            Expr::Call(c) => Kind::Call {
                func: self.e(&c.func),
                args: exprs(&c.arguments.args),
                keywords: c.arguments.keywords.len(),
            },
            Expr::Compare(c) => Kind::Compare {
                left: self.e(&c.operands[0]),
                ops: c
                    .ops
                    .iter()
                    .map(|o| matches!(o, CmpOp::In | CmpOp::NotIn))
                    .collect(),
                comparators: exprs(c.comparators()),
            },
            Expr::StringLiteral(s) => Kind::Str(s.value.to_str().to_owned()),
            Expr::NumberLiteral(n) => Kind::Num(match n.value {
                Number::Int(_) => Num::Int,
                Number::Float(_) => Num::Float,
                Number::Complex { .. } => Num::Complex,
            }),
            Expr::BytesLiteral(_)
            | Expr::BooleanLiteral(_)
            | Expr::NoneLiteral(_)
            | Expr::EllipsisLiteral(_) => Kind::Constant,
            Expr::Tuple(t) => Kind::Tuple(exprs(&t.elts)),
            Expr::List(l) => Kind::List(exprs(&l.elts)),
            Expr::Set(s) => Kind::Set(exprs(&s.elts)),
            Expr::Dict(d) => Kind::Dict {
                keys: d
                    .items
                    .iter()
                    .map(|i| i.key.as_ref().map(|k| self.e(k)))
                    .collect(),
                values: d.items.iter().map(|i| self.e(&i.value)).collect(),
            },
            Expr::Starred(s) => Kind::Starred(self.e(&s.value)),
            Expr::Named(n) => Kind::NamedExpr {
                target: self.e(&n.target),
            },
            Expr::Lambda(_) => Kind::Lambda,
            Expr::UnaryOp(u) => Kind::Unary {
                sign: matches!(u.op, UnaryOp::UAdd | UnaryOp::USub),
                operand: self.e(&u.operand),
            },
            Expr::BinOp(b) => Kind::BinOp {
                add_sub: matches!(b.op, Operator::Add | Operator::Sub),
                left: self.e(&b.left),
                right: self.e(&b.right),
            },
            _ => Kind::Other,
        }
    }

    /// The values of a `JoinedStr` (or `TemplateStr`) made of `parts`. `spec`: how many
    /// format specs of one f-string the replacement fields sit inside.
    fn pieces(&mut self, parts: impl Iterator<Item = Part<'a>>, spec: u32) -> Vec<Id> {
        fn add(pending: &mut Option<Piece>, value: &str, range: TextRange) {
            if value.is_empty() {
                return;
            }
            match pending {
                Some(p) => {
                    p.value.push_str(value);
                    p.end = range.end();
                }
                None => {
                    *pending = Some(Piece {
                        value: value.to_owned(),
                        start: range.start(),
                        end: range.end(),
                    });
                }
            }
        }
        let mut values = Vec::new();
        let mut pending: Option<Piece> = None;
        for part in parts {
            match part {
                Part::Literal(s) => add(&mut pending, &s.value, s.range),
                Part::Elements(elements) => {
                    for element in elements.iter() {
                        match element {
                            InterpolatedStringElement::Literal(l) => {
                                add(&mut pending, &l.value, l.range);
                            }
                            InterpolatedStringElement::Interpolation(i) => {
                                if let Some(debug) = &i.debug_text {
                                    let start = i.range.start() + TextSize::from(1);
                                    let text = debug.as_str();
                                    let range = TextRange::at(start, text.text_len());
                                    add(&mut pending, text, range);
                                }
                                if let Some(p) = pending.take() {
                                    values.push(self.piece(p));
                                }
                                values.push(self.formatted(i, spec));
                            }
                        }
                    }
                }
            }
        }
        if let Some(p) = pending.take() {
            values.push(self.piece(p));
        }
        values
    }

    fn piece(&mut self, p: Piece) -> Id {
        let (line, end) = self.lines_of(TextRange::new(p.start, p.end));
        self.push(Kind::Str(p.value), line, end, Vec::new())
    }

    fn formatted(&mut self, i: &'a ast::InterpolatedElement, spec: u32) -> Id {
        // Python 3.13 refuses a replacement field three format specs deep.
        if spec >= 3 {
            self.too_deep = true;
        }
        let mut children = vec![self.expr(&i.expression)];
        if let Some(format) = &i.format_spec {
            let values = self.pieces(std::iter::once(Part::Elements(&format.elements)), spec + 1);
            let (line, end) = self.lines_of(format.range);
            children.push(self.push(Kind::JoinedStr(values.clone()), line, end, values));
        }
        let (line, end) = self.lines_of(i.range);
        self.push(Kind::Formatted, line, end, children)
    }
}

enum Part<'a> {
    Literal(&'a ast::StringLiteral),
    Elements(&'a ast::InterpolatedStringElements),
}

/// The ids of an import's aliases: the last `count` alias children.
fn alias_ids(children: &[Id], count: usize, b: &Builder<'_>) -> Vec<Id> {
    let aliases: Vec<Id> = children
        .iter()
        .copied()
        .filter(|&c| matches!(b.nodes[c].kind, Kind::Alias { .. }))
        .collect();
    debug_assert_eq!(aliases.len(), count);
    aliases
}
