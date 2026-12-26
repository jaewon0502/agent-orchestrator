//! Which functions of a Python file a change wrote, and whether a file has names that it does
//! not show (DESIGN.md §27.8 rule 11).

use std::collections::BTreeSet;

use ruff_python_ast::comparable::ComparableStmt;
use ruff_python_ast::statement_visitor::{StatementVisitor, walk_stmt};
use ruff_python_ast::{ExceptHandler, ModModule, Stmt};

use super::{encoding, on_big_stack, source};

fn module(data: &[u8]) -> Option<ModModule> {
    source::parse(&encoding::decode_strict(data, encoding::for_parse(data)?)?)
}

/// The functions of a module and of its classes, each with the name pytest gives a test
/// there (`name`, `Class::name`).
pub(super) fn collect<'a>(prefix: &str, body: &'a [Stmt], out: &mut Vec<(String, &'a Stmt)>) {
    for stmt in body {
        match stmt {
            Stmt::FunctionDef(f) => out.push((format!("{prefix}{}", f.name), stmt)),
            Stmt::ClassDef(c) => collect(&format!("{prefix}{}::", c.name), &c.body, out),
            Stmt::With(w) => collect(prefix, &w.body, out),
            Stmt::For(f) => {
                collect(prefix, &f.body, out);
                collect(prefix, &f.orelse, out);
            }
            Stmt::While(w) => {
                collect(prefix, &w.body, out);
                collect(prefix, &w.orelse, out);
            }
            Stmt::Match(m) => {
                for case in &m.cases {
                    collect(prefix, &case.body, out);
                }
            }
            Stmt::If(i) => {
                collect(prefix, &i.body, out);
                for clause in &i.elif_else_clauses {
                    collect(prefix, &clause.body, out);
                }
            }
            Stmt::Try(t) => {
                collect(prefix, &t.body, out);
                for ExceptHandler::ExceptHandler(handler) in &t.handlers {
                    collect(prefix, &handler.body, out);
                }
                collect(prefix, &t.orelse, out);
                collect(prefix, &t.finalbody, out);
            }
            _ => {}
        }
    }
}

/// Whether a file takes in whatever another module holds (`from x import *`), at any depth and
/// however it is laid out. A file that cannot be read may do so.
pub(in crate::manager) fn takes_unknown_names(data: &[u8]) -> bool {
    struct Star(bool);
    impl StatementVisitor<'_> for Star {
        fn visit_stmt(&mut self, stmt: &Stmt) {
            if let Stmt::ImportFrom(import) = stmt {
                self.0 |= import.names.iter().any(|name| &name.name == "*");
            }
            walk_stmt(self, stmt);
        }
    }
    on_big_stack(|| {
        module(data).is_none_or(|module| {
            let mut star = Star(false);
            star.visit_body(&module.body);
            star.0
        })
    })
}

/// For each of the `new` files, the functions that none of the `old` ones holds under the same
/// name and with the same code. Comments and layout do not count, and neither does moving a
/// function to another file. A file Python cannot parse holds none.
pub(in crate::manager) fn written(old: &[Vec<u8>], new: &[Vec<u8>]) -> Vec<BTreeSet<String>> {
    on_big_stack(|| {
        let old: Vec<_> = old.iter().filter_map(|data| module(data)).collect();
        let mut before = Vec::new();
        for module in &old {
            collect("", &module.body, &mut before);
        }
        new.iter()
            .map(|data| {
                let Some(module) = module(data) else {
                    return BTreeSet::new();
                };
                let mut now = Vec::new();
                collect("", &module.body, &mut now);
                now.into_iter()
                    .filter(|(name, code)| {
                        !before.iter().any(|(old, was)| {
                            old == name && ComparableStmt::from(*was) == ComparableStmt::from(*code)
                        })
                    })
                    .map(|(name, _)| name)
                    .collect()
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_or_rewritten_functions_count_as_written() {
        let old = "import x\n\ndef test_a():\n    assert x.a()\n\n\
                   class TestB:\n    def test_b(self):\n        assert x.b()\n";
        let new = "import x\n\n# why\ndef test_a():\n    assert (x.a())  # same\n\n\
                   class TestB:\n    def test_b(self):\n        assert x.b() == 1\n\n\
                   if x:\n    @x.mark\n    def test_c():\n        pass\n";
        let written = |old: &[&str], new: &[&str]| {
            let bytes = |all: &[&str]| -> Vec<_> {
                all.iter().map(|text| text.as_bytes().to_vec()).collect()
            };
            written(&bytes(old), &bytes(new))
        };
        let names = |all: &[&str]| all.iter().map(|&n| n.to_owned()).collect::<BTreeSet<_>>();
        assert_eq!(
            written(&[old], &[new]),
            [names(&["TestB::test_b", "test_c"])]
        );
        // A file that only moved wrote nothing, and a broken one holds no function.
        assert_eq!(
            written(&[old], &[old, "def test_a(:\n"]),
            [names(&[]), names(&[])]
        );
        assert_eq!(written(&[], &[old]), [names(&["TestB::test_b", "test_a"])]);
    }
}
