//! What the tests of a Python file check, and where its code lets errors pass (DESIGN.md §27.8
//! rule 14).

use std::collections::HashSet;

use ruff_python_ast::token::TokenKind;
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{BoolOp, CmpOp, Decorator, ExceptHandler, Expr, ExprCall, Number, Stmt};
use ruff_text_size::{Ranged, TextSize};

use super::functions::collect;
use super::{encoding, on_big_stack, source};
use crate::manager::code_text::{Mark, Source, Test, half_of_digit, line};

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
                let mut look = Look::default();
                look.visit_stmt(code);
                look.test.asserts > 0
            })
            .filter_map(|(name, _)| name.rsplit("::").next())
            .collect();
        for (name, code) in functions.iter().filter(|(name, _)| is_test(name)) {
            let mut look = Look {
                helpers: Some(&helpers),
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
            swallowed: &mut found.swallowed,
            at: &at,
        };
        for stmt in body {
            marks.first = true;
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

fn always_true(e: &Expr) -> bool {
    match e {
        Expr::BooleanLiteral(b) => b.value,
        Expr::NumberLiteral(n) => !matches!(&n.value, Number::Int(i) if *i == 0),
        Expr::StringLiteral(s) => !s.value.is_empty(),
        Expr::BoolOp(b) if b.op == BoolOp::Or => b.values.iter().any(always_true),
        _ => false,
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

/// Up to here a difference is one of rounding, as `pytest.approx` allows by itself.
const ROUNDING: f64 = 1e-5;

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

/// Counts what one test asserts.
#[derive(Default)]
struct Look<'a> {
    helpers: Option<&'a HashSet<&'a str>>,
    test: Test,
}

impl Look<'_> {
    /// `assert a and b` says as much as two asserts, and so does one of two pairs.
    fn assert(&mut self, e: &Expr) {
        match e {
            Expr::BoolOp(b) if b.op == BoolOp::And => b.values.iter().for_each(|v| self.assert(v)),
            _ if always_true(e) => {}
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
                self.test.asserts += n;
                if c.ops.iter().all(|op| matches!(op, CmpOp::Eq | CmpOp::Is)) {
                    self.exact(n, &c.operands);
                }
            }
            _ => self.test.asserts += 1,
        }
    }

    /// `n` pairs of values in `sides` have to be the same, but for what a call in them allows.
    fn exact(&mut self, n: usize, sides: &[Expr]) {
        let mut look = Look::default();
        for side in sides {
            look.visit_expr(side);
        }
        let near = look.test.within.iter().filter(|t| **t > 0.0).count();
        self.test.exact += n;
        let same = std::iter::repeat_n(0.0, n.saturating_sub(near));
        self.test.within.extend(same);
    }

    fn call(&mut self, call: &ExprCall) {
        let name = dotted(&call.func);
        let last = name.rsplit('.').next().unwrap_or_default();
        if last.starts_with("assert") {
            self.test.asserts += 1;
            let exact = ["Equal", "equal", "Is", "called_once_with", "called_with"];
            let loose = last.contains("Not") || last.contains("lmost");
            if !loose && exact.iter().any(|e| last.ends_with(e)) {
                self.exact(1, &call.arguments.args);
            }
        } else if matches!(last, "raises" | "warns" | "fail") {
            self.test.asserts += 1;
        } else if self.helpers.is_some_and(|h| h.contains(last)) || last == "parametrize" {
            self.test.indirect = true;
        }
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
    swallowed: &'b mut Vec<(usize, usize)>,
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
        });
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
        for stmt in body {
            self.first = function;
            self.visit_stmt(stmt);
        }
        self.owner = outer;
    }

    fn decorator(&mut self, e: &Expr) {
        let name = dotted(e);
        let last = name.rsplit('.').next().unwrap_or_default();
        if !name.contains("mark.") && UNITTEST.contains(&last) {
            let condition = match e {
                Expr::Call(c) if last != "skip" => c.arguments.args.first(),
                _ => None,
            };
            self.mark(last, e.start(), condition.is_some_and(|c| !always_true(c)));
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
        match stmt {
            Stmt::FunctionDef(f) => {
                return self.inside(&f.name, &f.decorator_list, &f.body, true);
            }
            Stmt::ClassDef(c) => {
                return self.inside(&c.name, &c.decorator_list, &c.body, false);
            }
            Stmt::Expr(e) => {
                let name = dotted(&e.value);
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
                let name = r.exc.as_deref().map(dotted).unwrap_or_default();
                if name.rsplit('.').next() == Some("SkipTest") {
                    self.mark("SkipTest", r.start(), !first);
                }
            }
            Stmt::Try(t) => {
                for ExceptHandler::ExceptHandler(h) in &t.handlers {
                    if any_error(h.type_.as_deref()) && h.body.iter().all(does_nothing) {
                        self.swallowed
                            .push(((self.at)(h.start()), (self.at)(h.end())));
                    }
                }
            }
            Stmt::With(w) => {
                for item in &w.items {
                    if let Expr::Call(c) = &item.context_expr
                        && dotted(&c.func).ends_with("suppress")
                        && c.arguments.args.iter().any(|e| any_error(Some(e)))
                    {
                        let at = (self.at)(w.start());
                        self.swallowed.push((at, at));
                    }
                }
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        // `pytest.mark.skip`, as a decorator, in `pytestmark` or in `pytest.param(marks=...)`.
        let (name, call) = match expr {
            Expr::Call(c) => (dotted(&c.func), Some(c)),
            Expr::Attribute(_) => (dotted(expr), None),
            _ => (String::new(), None),
        };
        let last = name.rsplit_once("mark.").map_or("", |(_, last)| last);
        if matches!(last, "skip" | "skipif" | "xfail") {
            let condition = call.and_then(|c| c.arguments.args.first());
            let conditional = last != "skip" && condition.is_some_and(|c| !always_true(c));
            self.mark(last, expr.start(), conditional);
            return;
        }
        visitor::walk_expr(self, expr);
    }
}
