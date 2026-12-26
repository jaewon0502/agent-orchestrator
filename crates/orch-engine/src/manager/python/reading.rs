//! What the tests of a Python file check, and where its code lets errors pass (DESIGN.md §27.8
//! rule 14).

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use ruff_python_ast::comparable::ComparableExpr;
use ruff_python_ast::token::TokenKind;
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{
    BoolOp, CmpOp, Decorator, ExceptHandler, Expr, ExprCall, ExprName, Number, Stmt, UnaryOp,
};
use ruff_text_size::{Ranged, TextSize};

use super::functions::collect;
use super::{encoding, on_big_stack, source};
use crate::manager::asserts::{self, COMPARED, Check, ITSELF, NO_CALLS, ROUNDING, VALUE, WHOLE};
use crate::manager::code_text::{
    Handler, Mark, Quiet, Source, Test, half_of_digit, line, squeezed,
};

pub(in crate::manager) fn read(data: &[u8]) -> Option<Source> {
    on_big_stack(|| {
        let text = encoding::decode_strict(data, encoding::for_parse(data)?)?;
        // The limits first: past them the parser would run out of stack.
        source::parse(&text)?;
        let parsed = ruff_python_parser::parse_module(&text).ok()?;
        let at = |offset: TextSize| line(&text, offset.to_usize());
        let comments = parsed.tokens().iter();
        let comments = comments
            .filter(|t| t.kind() == TokenKind::Comment)
            .map(|t| (at(t.start()), text[t.range()].to_owned()))
            .collect();
        let body = &parsed.syntax().body;
        let mut functions = Vec::new();
        collect("", body, &mut functions);
        let mut found = Source {
            comments,
            ..Source::default()
        };
        // Functions of the file that check something for the tests that call them.
        let helpers: HashSet<&str> = functions
            .iter()
            .filter(|(name, _)| !is_test(name))
            .filter(|(_, code)| {
                let mut look = Look {
                    text: &text,
                    ..Look::default()
                };
                look.visit_stmt(code);
                look.test.asserts > 0
            })
            .filter_map(|(name, _)| name.rsplit("::").next())
            .collect();
        for (name, code) in functions.iter().filter(|(name, _)| is_test(name)) {
            let mut look = Look {
                helpers: Some(&helpers),
                text: &text,
                ..Look::default()
            };
            look.visit_stmt(code);
            look.test.name.clone_from(name);
            look.test.line = at(code.start());
            found.tests.push(look.test);
        }
        let mut marks = Marks {
            owner: String::new(),
            first: false,
            found: &mut found.marks,
            handlers: &mut found.handlers,
            text: &text,
            names: names(body),
            waiting: HashMap::new(),
            at: &at,
        };
        for stmt in body {
            marks.first = true;
            // A class may leave its tests to those that are made from it.
            marks.no_test(stmt, false);
            marks.visit_stmt(stmt);
        }
        Some(found)
    })
}

/// Whether pytest and unittest run a function of this name.
fn is_test(name: &str) -> bool {
    name.rsplit("::")
        .next()
        .is_some_and(|name| name.starts_with("test"))
}

/// `a.b.c` of the expression, and of the function of a call.
fn dotted(e: &Expr) -> String {
    match e {
        Expr::Name(n) => n.id.to_string(),
        Expr::Attribute(a) => format!("{}.{}", dotted(&a.value), a.attr),
        Expr::Call(c) => dotted(&c.func),
        _ => String::new(),
    }
}

/// Whether the expression is always true or always false.
fn constant(e: &Expr) -> Option<bool> {
    match e {
        Expr::BooleanLiteral(b) => Some(b.value),
        Expr::NoneLiteral(_) => Some(false),
        Expr::NumberLiteral(n) => Some(!matches!(&n.value, Number::Int(i) if *i == 0)),
        Expr::StringLiteral(s) => Some(!s.value.is_empty()),
        Expr::UnaryOp(u) if u.op == UnaryOp::Not => constant(&u.operand).map(|b| !b),
        Expr::BoolOp(b) => {
            // The value that settles it, whatever the others are.
            let settles = b.op == BoolOp::Or;
            let mut values = b.values.iter().map(constant);
            if values.clone().any(|v| v == Some(settles)) {
                Some(settles)
            } else {
                values.all(|v| v.is_some()).then_some(!settles)
            }
        }
        Expr::Compare(c) if c.operands.iter().all(Expr::is_literal_expr) => {
            let same = |a: &Expr, b: &Expr| ComparableExpr::from(a) == ComparableExpr::from(b);
            match (&*c.ops, &*c.operands) {
                ([CmpOp::Eq], [a, b]) => Some(same(a, b)),
                ([CmpOp::NotEq], [a, b]) => Some(!same(a, b)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A condition of a mark of pytest, which runs one that is a string.
fn mark_condition(e: &Expr) -> Option<bool> {
    match e {
        Expr::StringLiteral(s) => match s.value.to_str().trim() {
            "True" | "1" => Some(true),
            "False" | "0" => Some(false),
            _ => None,
        },
        _ => constant(e),
    }
}

/// Whether a mark that stops a test under any of `conditions` always does, or never does.
/// Without one it always does.
fn stops(conditions: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let all: Vec<_> = conditions.collect();
    if all.is_empty() || all.contains(&Some(true)) {
        Some(true)
    } else {
        (!all.contains(&None)).then_some(false)
    }
}

/// The argument of the call that is named `name`, and otherwise the one at `at`.
fn argument<'a>(call: &'a ExprCall, name: &str, at: usize) -> Option<&'a Expr> {
    let keywords = &call.arguments.keywords;
    let named = |arg: Option<&str>| arg == Some(name);
    let keyword = keywords.iter().find(|k| named(k.arg.as_deref()));
    keyword.map_or_else(|| call.arguments.args.get(at), |k| Some(&k.value))
}

/// What the file calls pytest, unittest and what it takes from them by name.
fn names(body: &[Stmt]) -> HashMap<String, String> {
    let mut found = HashMap::new();
    for stmt in body {
        let (names, prefix) = match stmt {
            Stmt::ImportFrom(i) => (&i.names, i.module.as_deref()),
            Stmt::Import(i) => (&i.names, None),
            _ => continue,
        };
        for name in names {
            let full = match prefix {
                Some(module) => format!("{module}.{}", name.name),
                None => name.name.to_string(),
            };
            let module = full.split('.').next().unwrap_or_default();
            if matches!(module, "pytest" | "unittest") {
                let local = name.asname.as_ref().unwrap_or(&name.name);
                found.insert(local.to_string(), full);
            }
        }
    }
    found
}

/// Whether what stands after the statement never runs.
fn leaves(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return(_) => true,
        Stmt::If(i) => constant(&i.test) == Some(true) && i.body.iter().any(leaves),
        _ => false,
    }
}

/// The `return` that [`leaves`] found.
fn return_in(stmt: &Stmt) -> &Stmt {
    match stmt {
        Stmt::If(i) => i.body.iter().find(|s| leaves(s)).map_or(stmt, return_in),
        _ => stmt,
    }
}

fn float(e: &Expr) -> Option<f64> {
    let Expr::NumberLiteral(n) = e else {
        return None;
    };
    match &n.value {
        Number::Int(i) => i.as_i64().map(|i| i as f64),
        Number::Float(f) => Some(*f),
        Number::Complex { .. } => None,
    }
}

/// The difference that a call of `name` lets pass, when it compares two numbers that need not be
/// the same. Infinite when the text does not say it.
fn tolerance(name: &str, call: &ExprCall) -> Option<f64> {
    let digits = name.contains("lmost");
    let close = matches!(
        name,
        "approx" | "isclose" | "allclose" | "assert_allclose" | "assert_close" | "assertAllClose"
    );
    if !digits && !close {
        return None;
    }
    let mut widest = 0f64;
    let mut take = |e: &Expr, places: bool| {
        let n = float(e).unwrap_or(f64::INFINITY);
        widest = widest.max(if places && n.is_finite() {
            half_of_digit(n)
        } else {
            n
        });
    };
    let values = if name == "approx" { 1 } else { 2 };
    let more = call.arguments.args.iter().skip(values);
    for e in more.take(if digits { 1 } else { 2 }) {
        take(e, digits);
    }
    for keyword in &call.arguments.keywords {
        match keyword.arg.as_ref().map_or("", |n| n.as_str()) {
            "abs" | "rel" | "abs_tol" | "rel_tol" | "delta" | "atol" | "rtol" => {
                take(&keyword.value, false);
            }
            "places" | "decimal" => take(&keyword.value, true),
            _ => {}
        }
    }
    Some(if widest > ROUNDING { widest } else { 0.0 })
}

/// Whether a method of this name lets more than one value pass.
fn is_loose(name: &str) -> bool {
    ["Not", "lmost", "CountEqual"]
        .iter()
        .any(|l| name.contains(l))
}

/// Whether an assert of unittest, of a mock or of numpy asks for one value.
fn is_exact(name: &str) -> bool {
    let exact = [
        "Equal",
        "equal",
        "Is",
        "IsNone",
        "called_once",
        "called_once_with",
        "called_with",
        "not_called",
        "awaited_once",
        "awaited_once_with",
        "awaited_with",
        "not_awaited",
    ];
    !is_loose(name) && exact.iter().any(|e| name.ends_with(e))
}

/// `what` is somewhere in `on`.
fn part(on: String, what: &str) -> Check {
    if asserts::any_text(what) {
        Check::loose(on, "part", Vec::new())
    } else {
        Check::new(on, "part", vec![what.to_owned()], 2)
    }
}

/// Counts what one test asserts.
#[derive(Default)]
struct Look<'a> {
    helpers: Option<&'a HashSet<&'a str>>,
    text: &'a str,
    test: Test,
}

impl Look<'_> {
    /// `assert a and b` says as much as two asserts, and so does one of two pairs.
    fn assert(&mut self, e: &Expr) {
        match e {
            Expr::BoolOp(b) if b.op == BoolOp::And => {
                return b.values.iter().for_each(|v| self.assert(v));
            }
            _ if constant(e) == Some(true) => return,
            Expr::Compare(c) => {
                let n = c
                    .operands
                    .iter()
                    .filter_map(|side| match side {
                        Expr::Tuple(t) => Some(t.elts.len()),
                        _ => None,
                    })
                    .max()
                    .unwrap_or(1)
                    .max(c.ops.len());
                let checks = self.says(e, true);
                // `assert x == x` says nothing.
                if asserts::are_idle(&checks) {
                    return self.test.checks.extend(checks);
                }
                self.test.asserts += n;
                let same = c.ops.iter().all(|op| matches!(op, CmpOp::Eq | CmpOp::Is));
                if same && !checks.iter().any(|c| c.how == ITSELF) {
                    self.exact(n, &c.operands);
                    self.test.none += checks.iter().filter(|c| c.nothing()).count();
                }
            }
            _ => self.test.asserts += 1,
        }
        let checks = self.says(e, true);
        self.test.checks.extend(checks);
    }

    /// `n` pairs of values in `sides` have to be the same, but for what a call in them allows.
    fn exact(&mut self, n: usize, sides: &[Expr]) {
        let mut look = Look::default();
        for side in sides {
            look.visit_expr(side);
        }
        let near = look.test.within.iter().filter(|t| **t > 0.0).count();
        self.test.exact += n;
        self.test.partial += n;
        let same = std::iter::repeat_n(0.0, n.saturating_sub(near));
        self.test.within.extend(same);
    }

    fn said(&self, e: &impl Ranged) -> String {
        squeezed(
            self.text
                .get(Range::<usize>::from(e.range()))
                .unwrap_or_default(),
        )
    }

    /// What the condition says when it is `holds`, without what says nothing.
    fn says(&self, e: &Expr, holds: bool) -> Vec<Check> {
        let checks = match e {
            Expr::UnaryOp(u) if u.op == UnaryOp::Not => return self.says(&u.operand, !holds),
            Expr::BoolOp(b) => {
                let all: Vec<_> = b.values.iter().flat_map(|v| self.says(v, holds)).collect();
                if (b.op == BoolOp::And) == holds {
                    all
                } else {
                    asserts::either(all, false)
                }
            }
            Expr::Compare(c) => match (&*c.ops, &*c.operands) {
                ([op], [a, b]) => self.compares(*op, a, b, holds),
                _ => {
                    let all = c.operands.iter().filter(|e| !e.is_literal_expr());
                    all.map(|e| Check::loose(self.part(e).0, COMPARED, Vec::new()))
                        .collect()
                }
            },
            Expr::Call(c) => {
                let name = dotted(&c.func);
                let last = name.rsplit('.').next().unwrap_or_default();
                let args: Vec<String> = c.arguments.args.iter().map(|a| self.said(a)).collect();
                let check = match (last, &args[..]) {
                    ("isinstance" | "issubclass" | "hasattr", [on, ..]) => {
                        Check::loose(on, "kind", args[1..].to_vec())
                    }
                    ("isclose" | "allclose", [on, to, ..]) => Check {
                        exact: false,
                        within: tolerance(last, c).unwrap_or_default(),
                        ..Check::value(on, to, WHOLE)
                    },
                    ("startswith" | "endswith", [what]) if let Expr::Attribute(of) = &*c.func => {
                        part(self.said(&*of.value), what)
                    }
                    _ => Check::loose(self.said(e), "true", Vec::new()),
                };
                vec![check.turned(!holds)]
            }
            _ => vec![Check::loose(self.said(e), "true", Vec::new()).turned(!holds)],
        };
        checks.into_iter().filter_map(Check::settled).collect()
    }

    fn compares(&self, op: CmpOp, a: &Expr, b: &Expr, holds: bool) -> Vec<Check> {
        match op {
            CmpOp::Eq | CmpOp::Is | CmpOp::NotEq | CmpOp::IsNot => {
                let not = matches!(op, CmpOp::NotEq | CmpOp::IsNot) == holds;
                if let (Expr::Tuple(a), Expr::Tuple(b)) = (a, b)
                    && a.elts.len() == b.elts.len()
                    && !not
                {
                    let pairs = a.elts.iter().zip(&b.elts);
                    return pairs.map(|(a, b)| self.same(a, b)).collect();
                }
                vec![self.same(a, b).turned(not)]
            }
            CmpOp::In | CmpOp::NotIn => {
                let of = matches!(b, Expr::Tuple(_) | Expr::List(_) | Expr::Set(_));
                let check = if of && !a.is_literal_expr() {
                    Check::loose(self.said(a), "one of several", Vec::new())
                } else {
                    part(self.said(b), &self.said(a))
                };
                vec![check.turned((op == CmpOp::NotIn) == holds)]
            }
            _ => {
                let (on, to) = if a.is_literal_expr() { (b, a) } else { (a, b) };
                vec![Check::loose(self.part(on).0, COMPARED, vec![self.said(to)])]
            }
        }
    }

    /// The thing that an expression looks at, and how if that is only a part of it.
    fn part(&self, e: &Expr) -> (String, Option<&'static str>) {
        const PARTS: [&str; 6] = ["set", "frozenset", "sorted", "len", "Counter", "type"];
        if let Expr::Call(c) = e
            && let Some(of) = c.arguments.args.first()
        {
            let name = dotted(&c.func);
            let how = PARTS.iter().find(|p| name.rsplit('.').next() == Some(p));
            if let Some(how) = how {
                return (self.said(of), Some(how));
            }
        }
        (self.said(e), None)
    }

    /// `on == to`, and `len(on) == n` or `set(on) == set(to)`, which look at a part of it. The
    /// second may be all there is to say of a set.
    fn same(&self, on: &Expr, to: &Expr) -> Check {
        let (on, to) = if on.is_literal_expr() {
            (to, on)
        } else {
            (on, to)
        };
        match self.part(on) {
            (on, Some(how)) => Check {
                doubt: true,
                ..Check::new(on, how, vec![self.part(to).0], 2)
            },
            (on, None) => match to {
                Expr::Call(c) if dotted(&c.func).ends_with("approx") => {
                    let to = c.arguments.args.first();
                    Check {
                        within: tolerance("approx", c).unwrap_or_default(),
                        ..Check::value(on, to.map_or(String::new(), |e| self.said(e)), WHOLE)
                    }
                }
                _ => Check::value(on, self.said(to), WHOLE),
            },
        }
    }

    /// What `raises`, the asserts of `unittest` and of numpy, and those of mocks ask for.
    fn method(&self, name: &str, call: &ExprCall) -> Vec<Check> {
        let args = &call.arguments;
        let said: Vec<String> = args.args.iter().map(|a| self.said(a)).collect();
        if matches!(name, "raises" | "assertRaises" | "assertRaisesRegex") {
            let Some(class) = args.args.first() else {
                return Vec::new();
            };
            let what = match name {
                "assertRaisesRegex" => argument(call, "expected_regex", 1),
                "raises" => argument(call, "match", usize::MAX),
                _ => None,
            };
            let what = what.map(|m| self.said(m));
            let to: Vec<_> = what.into_iter().filter(|m| !asserts::any_text(m)).collect();
            let any = any_error(Some(class));
            return vec![if any && to.is_empty() {
                Check::loose("raises", "raises", to)
            } else {
                let how = if any { "raises" } else { &said[0] };
                let rank = 1 + 2 * u8::from(!any) + u8::from(!to.is_empty());
                Check::new("raises", how, to, rank)
            }];
        }
        if let Expr::Attribute(of) = &*call.func
            && let Some(mock) = name.strip_prefix("assert_")
        {
            let on = self.said(&*of.value);
            let keywords = args.keywords.iter().map(|k| self.said(k));
            let mut said: Vec<String> = said.iter().cloned().chain(keywords).collect();
            let check = match mock {
                "not_called" | "not_awaited" => Some(Check::new(&on, NO_CALLS, Vec::new(), 5)),
                "called" | "awaited" => Some(Check::loose(&on, "called", Vec::new())),
                "called_once" | "awaited_once" => {
                    Some(Check::new(&on, "called", vec!["once".to_owned()], 2))
                }
                "called_once_with" | "awaited_once_with" => {
                    said.push("once".to_owned());
                    Some(Check::new(&on, "called with", said, 5))
                }
                "called_with" | "awaited_with" => Some(Check::new(&on, "called with", said, 4)),
                "any_call" | "any_await" => Some(Check::new(&on, "called with", said, WHOLE)),
                _ => None,
            };
            if check.is_some() {
                return check.into_iter().collect();
            }
        }
        let value = |rank: u8| match &said[..] {
            [on, to, ..] if asserts::is_plain(on) => Check::value(to, on, rank),
            [on, to, ..] => Check::value(on, to, rank),
            _ => Check::default(),
        };
        let Some(first) = said.first() else {
            return Vec::new();
        };
        let none = |not: bool| Check::value(first, "None", WHOLE).turned(not);
        let check = match name {
            "assertFalse" => return self.says(&args.args[0], false),
            "assertIsNone" => none(false),
            "assertIsNotNone" => none(true),
            _ if said.len() < 2 => return Vec::new(),
            "assertCountEqual" => Check::new(first, VALUE, vec![said[1].clone()], 2),
            "assertNotEqual" | "assertIsNot" => value(WHOLE).turned(true),
            "assertIn" | "assertNotIn" => {
                let [a, b] = [&args.args[0], &args.args[1]];
                return self.compares(CmpOp::In, a, b, name == "assertIn");
            }
            "assertRegex" => part(first.clone(), &said[1]),
            "assertNotRegex" => part(first.clone(), &said[1]).turned(true),
            "assertGreater" | "assertGreaterEqual" | "assertLess" | "assertLessEqual" => {
                Check::loose(first, COMPARED, vec![name.to_owned(), said[1].clone()])
            }
            "assertIsInstance" => Check::loose(first, "kind", vec![said[1].clone()]),
            _ if tolerance(name, call).is_some() => {
                let within = tolerance(name, call).unwrap_or_default();
                Check {
                    exact: false,
                    // One that is as close as this may still be another.
                    rank: 2,
                    doubt: true,
                    within,
                    ..value(2)
                }
            }
            "assertIs" => value(WHOLE),
            _ if is_exact(name) => value(WHOLE),
            _ => return Vec::new(),
        };
        vec![check]
    }

    fn call(&mut self, call: &ExprCall) {
        let name = dotted(&call.func);
        let last = name.rsplit('.').next().unwrap_or_default();
        let read = self.method(last, call);
        let some = !read.is_empty();
        let read: Vec<_> = read.into_iter().filter_map(Check::settled).collect();
        if let ("assertTrue", Some(e)) = (last, call.arguments.args.first()) {
            self.assert(e);
        } else if some && asserts::are_idle(&read) {
            // It compares a value with itself.
        } else if last.starts_with("assert") {
            self.test.asserts += 1;
            if is_exact(last) && !read.iter().any(|c| c.how == ITSELF) {
                self.exact(1, &call.arguments.args);
                self.test.none += read.iter().filter(|c| c.nothing()).count();
            }
            self.test.partial += usize::from(last == "assertCountEqual");
        } else if matches!(last, "raises" | "warns" | "fail") {
            self.test.asserts += 1;
        } else if self.helpers.is_some_and(|h| h.contains(last)) || last == "parametrize" {
            self.test.indirect = true;
        }
        self.test.checks.extend(read);
        // One of `approx` that allows no more than rounding is as good as the value itself.
        let allows = tolerance(last, call).filter(|t| last != "approx" || *t > 0.0);
        self.test.within.extend(allows);
    }
}

impl<'a> Visitor<'a> for Look<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if let Stmt::Assert(a) = stmt {
            self.assert(&a.test);
        }
        // Nothing reaches what stands under a condition that never holds.
        if let Stmt::If(i) = stmt
            && constant(&i.test) == Some(false)
        {
            let rest = i.elif_else_clauses.iter();
            return rest.for_each(|clause| visitor::walk_elif_else_clause(self, clause));
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr {
            self.call(call);
        }
        visitor::walk_expr(self, expr);
    }
}

/// Finds what keeps tests from running, and the handlers that swallow errors.
struct Marks<'b> {
    owner: String,
    /// The next statement is one of the function or the file itself, not of a branch in it.
    first: bool,
    found: &'b mut Vec<Mark>,
    handlers: &'b mut Vec<Handler>,
    text: &'b str,
    /// See [`names`].
    names: HashMap<String, String>,
    /// The marks that the file gave a name of its own, for the tests that take them.
    waiting: HashMap<String, Vec<Mark>>,
    at: &'b dyn Fn(TextSize) -> usize,
}

/// The skips of unittest, which are decorators.
const UNITTEST: [&str; 4] = ["skip", "skipIf", "skipUnless", "expectedFailure"];

impl Marks<'_> {
    fn mark(&mut self, what: &str, at: TextSize, conditional: bool) {
        self.found.push(Mark {
            owner: self.owner.clone(),
            what: what.to_owned(),
            line: (self.at)(at),
            conditional,
            told: false,
        });
    }

    /// `__test__ = False`: pytest takes none of the tests here.
    fn no_test(&mut self, stmt: &Stmt, told: bool) {
        if let Stmt::Assign(a) = stmt
            && a.targets.iter().any(|t| dotted(t) == "__test__")
            && constant(&a.value) == Some(false)
        {
            self.mark("__test__", stmt.start(), told);
            if let Some(mark) = self.found.last_mut() {
                mark.told = told;
            }
        }
    }

    /// The name with what the file calls pytest or its function put right.
    fn full(&self, name: String) -> String {
        let (first, rest) = name.split_once('.').unwrap_or((&name, ""));
        match self.names.get(first) {
            Some(full) if rest.is_empty() => full.clone(),
            Some(full) => format!("{full}.{rest}"),
            None => name,
        }
    }

    /// Look at a function or a class under its own name.
    fn inside(&mut self, name: &str, decorators: &[Decorator], body: &[Stmt], function: bool) {
        let outer = self.owner.clone();
        if !outer.is_empty() {
            self.owner.push_str("::");
        }
        self.owner.push_str(name);
        for d in decorators {
            self.decorator(&d.expression);
            self.visit_expr(&d.expression);
        }
        for (i, stmt) in body.iter().enumerate() {
            if function && is_test(name) && leaves(stmt) && i + 1 < body.len() {
                self.mark("return", return_in(stmt).start(), false);
            }
            if !function {
                self.no_test(stmt, true);
            }
            self.first = function;
            self.visit_stmt(stmt);
        }
        self.owner = outer;
    }

    /// Whether the statement only gives marks a name, for tests to take them.
    fn waits(&mut self, stmt: &Stmt) -> bool {
        let Stmt::Assign(a) = stmt else { return false };
        let [Expr::Name(name)] = &*a.targets else {
            return false;
        };
        if !self.owner.is_empty() || name.id == "pytestmark" {
            return false;
        }
        let before = self.found.len();
        self.decorator(&a.value);
        self.visit_expr(&a.value);
        let marks = self.found.split_off(before);
        self.waiting.insert(name.id.to_string(), marks);
        true
    }

    /// The marks that `name` stands for are on the test here.
    fn waited(&mut self, name: &ExprName) {
        for mark in self.waiting.get(name.id.as_str()).into_iter().flatten() {
            self.found.push(Mark {
                owner: self.owner.clone(),
                line: (self.at)(name.start()),
                ..mark.clone()
            });
        }
    }

    fn decorator(&mut self, e: &Expr) {
        let name = self.full(dotted(e));
        let last = name.rsplit('.').next().unwrap_or_default();
        if !name.contains("mark.") && UNITTEST.contains(&last) {
            let condition = match e {
                Expr::Call(c) if last.starts_with("skip") && last != "skip" => {
                    argument(c, "condition", 0)
                }
                _ => None,
            };
            let stops = match condition {
                None if !e.is_call_expr() && matches!(last, "skipIf" | "skipUnless") => None,
                None => Some(true),
                Some(c) if last == "skipUnless" => constant(c).map(|runs| !runs),
                Some(c) => constant(c),
            };
            if stops != Some(false) {
                self.mark(last, e.start(), stops.is_none());
            }
        }
    }
}

/// An error of any kind, or none named.
fn any_error(e: Option<&Expr>) -> bool {
    match e {
        None => true,
        Some(Expr::Tuple(t)) => t.elts.iter().any(|e| any_error(Some(e))),
        Some(e) => matches!(&*dotted(e), "Exception" | "BaseException"),
    }
}

/// What a handler with this body says of the error, if that is nothing.
fn quiet(body: &[Stmt]) -> Option<Quiet> {
    let leaves = |stmt: &Stmt| match stmt {
        Stmt::Return(r) => r.value.as_deref().is_none_or(Expr::is_none_literal_expr),
        Stmt::Continue(_) | Stmt::Break(_) => true,
        _ => false,
    };
    if body.iter().all(does_nothing) {
        Some(Quiet::Every)
    } else {
        let silent = body.iter().all(|s| does_nothing(s) || leaves(s));
        silent.then_some(Quiet::Leaves)
    }
}

fn does_nothing(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Pass(_) => true,
        Stmt::Expr(e) => matches!(&*e.value, Expr::EllipsisLiteral(_) | Expr::StringLiteral(_)),
        _ => false,
    }
}

impl<'a> Visitor<'a> for Marks<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let first = std::mem::take(&mut self.first);
        if self.waits(stmt) {
            return;
        }
        match stmt {
            Stmt::FunctionDef(f) => {
                return self.inside(&f.name, &f.decorator_list, &f.body, true);
            }
            Stmt::ClassDef(c) => {
                return self.inside(&c.name, &c.decorator_list, &c.body, false);
            }
            Stmt::Expr(e) => {
                let name = self.full(dotted(&e.value));
                let last = name.rsplit('.').next().unwrap_or_default();
                let skips = matches!(
                    &*name,
                    "pytest.skip" | "pytest.xfail" | "pytest.importorskip"
                ) || last == "skipTest";
                if skips && matches!(&*e.value, Expr::Call(_)) {
                    let conditional = !first || last == "importorskip";
                    self.mark(last, e.start(), conditional);
                }
            }
            Stmt::Raise(r) => {
                let name = self.full(r.exc.as_deref().map(dotted).unwrap_or_default());
                if name.ends_with("SkipTest") || name == "pytest.skip.Exception" {
                    self.mark("SkipTest", r.start(), !first);
                }
            }
            Stmt::Try(t) => {
                for ExceptHandler::ExceptHandler(h) in &t.handlers {
                    if any_error(h.type_.as_deref()) {
                        let of = h.type_.as_ref().map(|t| Range::<usize>::from(t.range()));
                        let of = of.and_then(|at| self.text.get(at)).unwrap_or_default();
                        self.handlers.push(Handler {
                            from: (self.at)(h.start()),
                            to: (self.at)(h.end()),
                            head: squeezed(&format!("except {of}")),
                            quiet: quiet(&h.body),
                        });
                    }
                }
            }
            Stmt::With(w) => {
                for item in &w.items {
                    if let Expr::Call(c) = &item.context_expr
                        && dotted(&c.func).ends_with("suppress")
                        && c.arguments.args.iter().any(|e| any_error(Some(e)))
                    {
                        let first = w.body.first().map_or(w.start(), |s| s.start());
                        self.handlers.push(Handler {
                            from: (self.at)(w.start()),
                            to: (self.at)(first),
                            head: "suppress".to_owned(),
                            quiet: Some(Quiet::Every),
                        });
                    }
                }
            }
            // What stands under a condition that always holds is no branch.
            Stmt::If(i) if constant(&i.test) == Some(true) => {
                for stmt in &i.body {
                    self.first = first;
                    self.visit_stmt(stmt);
                }
                return;
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Name(name) = expr {
            self.waited(name);
        }
        // `pytest.mark.skip`, as a decorator, in `pytestmark` or in `pytest.param(marks=...)`.
        let (name, call) = match expr {
            Expr::Call(c) => (self.full(dotted(&c.func)), Some(c)),
            Expr::Attribute(_) => (self.full(dotted(expr)), None),
            _ => (String::new(), None),
        };
        let last = name.rsplit_once("mark.").map_or("", |(_, last)| last);
        if matches!(last, "skip" | "skipif" | "xfail") {
            let stops = match call {
                Some(c) if last != "skip" => match argument(c, "condition", usize::MAX) {
                    Some(condition) => mark_condition(condition),
                    None => stops(c.arguments.args.iter().map(mark_condition)),
                },
                // Its condition may come where the name is taken.
                None if last == "skipif" => None,
                _ => Some(true),
            };
            if stops != Some(false) {
                self.mark(last, expr.start(), stops.is_none());
            }
            return;
        }
        let no_rows = |e: &Expr| match e {
            Expr::List(l) => l.elts.is_empty(),
            Expr::Tuple(t) => t.elts.is_empty(),
            _ => false,
        };
        if last == "parametrize"
            && call.is_some_and(|c| argument(c, "argvalues", 1).is_some_and(no_rows))
        {
            self.mark("parametrize without rows", expr.start(), false);
        }
        visitor::walk_expr(self, expr);
    }
}
