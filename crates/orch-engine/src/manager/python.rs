//! Narrow Python AST gate for local execution (PORTING §6).
//! Use the interpreter's isolated standard-library parser. Only a subset of
//! nodes has a complete static decision here. Other changes stay pending.

use std::sync::LazyLock;

use regex::Regex;

use super::local::{Local, Problem};
use super::ports::Check;
use super::pytest_collect::PytestCollect;
use crate::gitops::{CanonicalError, EXEC_MODE, FILE_MODE};
use crate::{protected, testfiles};

pub(super) enum Decision {
    Clean,
    Pending,
    Failed,
}

pub(super) fn inspect(
    local: &Local,
    job: &Check<'_>,
    collect: &PytestCollect,
) -> Result<Decision, CanonicalError> {
    for c in job.git.changes::<&str>(job.from_tree, job.tree, &[])? {
        let Some(name) = c.path.to_str() else {
            return Ok(Decision::Pending);
        };
        let Some(oid) = c.new_blob else { continue };
        if !matches!(c.new_mode.as_str(), FILE_MODE | EXEC_MODE)
            || testfiles::language(name) != Some("python")
        {
            continue;
        }
        let file = job
            .git
            .blob_text(&oid, super::added::MAX_SCAN_CHARS as u64)?;
        // The added-line scan only covers UTF-8 without a coding cookie.
        if file.truncated
            || file.binary
            || file.text.contains('\u{fffd}')
            || file
                .text
                .lines()
                .take(2)
                .any(|line| line.contains("coding"))
        {
            return Ok(Decision::Pending);
        }
        let test = testfiles::is_test_file(name, &collect.test_roots)
            || protected::matches_any(name, job.acceptance_paths, true);
        match local.parse_ast(file.text.as_bytes()) {
            Ok(dump) if supported(&dump, test) => {}
            Err(Problem::Failed) if !test => return Ok(Decision::Failed),
            _ => return Ok(Decision::Pending),
        }
    }
    Ok(Decision::Clean)
}

// Match AST node names outside string literals. Only direct function calls,
// plain assignments, comparisons, imports and simple expressions are covered.
// In particular no attribute writes, module mutation or dynamic lookup.
fn supported(dump: &str, test: bool) -> bool {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s)'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|[A-Za-z_]\w*\("#).unwrap()
    });
    if !dump.trim_start().starts_with("Module(") {
        return false;
    }
    TOKENS.find_iter(dump).all(|m| {
        let token = m.as_str();
        if let Some(node) = token.strip_suffix('(') {
            return matches!(
                node,
                "Module"
                    | "FunctionDef"
                    | "arguments"
                    | "arg"
                    | "Return"
                    | "Pass"
                    | "Assert"
                    | "Assign"
                    | "AnnAssign"
                    | "Name"
                    | "Constant"
                    | "Expr"
                    | "Load"
                    | "Store"
                    | "Compare"
                    | "Eq"
                    | "NotEq"
                    | "Lt"
                    | "LtE"
                    | "Gt"
                    | "GtE"
                    | "Is"
                    | "IsNot"
                    | "In"
                    | "NotIn"
                    | "BinOp"
                    | "Add"
                    | "Sub"
                    | "Mult"
                    | "Div"
                    | "FloorDiv"
                    | "Mod"
                    | "UnaryOp"
                    | "UAdd"
                    | "USub"
                    | "Not"
                    | "BoolOp"
                    | "And"
                    | "Or"
                    | "List"
                    | "Tuple"
                    | "Dict"
                    | "If"
                    | "IfExp"
                    | "ImportFrom"
                    | "alias"
                    | "keyword"
            ) || (node == "Call" && dump[m.end()..].trim_start().starts_with("func=Name("));
        }
        let text = &token[1..token.len() - 1];
        let folded = text.to_ascii_lowercase();
        if folded.contains("junit") || folded.contains("/out") || folded.contains("pytest") {
            return false;
        }
        if !test
            && text.split('.').any(|part| {
                matches!(part, "test" | "tests" | "conftest")
                    || part.starts_with("test_")
                    || part.ends_with("_test")
            })
        {
            return false;
        }
        !text.contains("__")
            && !text.contains('\\')
            && !text.contains("pluggy")
            && !matches!(
                text,
                "*" | "sys"
                    | "os"
                    | "builtins"
                    | "importlib"
                    | "import_module"
                    | "eval"
                    | "exec"
                    | "compile"
                    | "globals"
                    | "locals"
                    | "vars"
                    | "setattr"
                    | "delattr"
                    | "getattr"
                    | "open"
                    | "breakpoint"
                    | "mock"
                    | "unittest.mock"
                    | "monkeypatch"
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_recognized_nodes_and_rejects_dynamic_access() {
        assert!(supported(
            "Module(body=[Assert(test=Call(func=Name(id='add', ctx=Load())))])",
            false
        ));
        for dump in [
            "",
            "Module(body=[Attribute(value=Name(id='calc'))])",
            "Module(body=[Call(func=Name(id='getattr'))])",
            "Module(body=[ImportFrom(module='pytest')])",
            "Module(body=[Name(id='__import__')])",
            "Module(body=[FutureNode()])",
            "Module(body=[ImportFrom(module='tests.helpers')])",
            "Module(body=[alias(name='conftest')])",
            "Module(body=[Constant(value='/out/*.xml')])",
            "Module(body=[Constant(value='--JUnitXml')])",
        ] {
            assert!(!supported(dump, false));
        }
    }
}
