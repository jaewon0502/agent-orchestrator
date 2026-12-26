//! Comments that turn a rule off: on other code, on more code, and on less.

use super::*;

const RULE: &str = "rule_disabled";

const TOOLS: [(&str, &str); 6] = [
    ("ruff.toml", "[lint]\n"),
    ("mypy.ini", "[mypy]\n"),
    ("tsconfig.json", "{}"),
    ("eslint.config.js", "export default [];\n"),
    ("clippy.toml", ""),
    (".coveragerc", "[run]\n"),
];

fn change(old: &[(&str, &str)], new: &[(&str, &str)]) -> (Places, Places) {
    found_in(&[old, &TOOLS].concat(), &[new, &TOOLS].concat())
}

fn at(path: &str, line: usize) -> Places {
    vec![(RULE.to_owned(), path.to_owned(), line)]
}

#[test]
fn a_suppression_on_a_common_line_of_other_code_is_new() {
    let mut wrong = String::new();
    let py = |does: &str, line: &str| format!("X = 1\n\n\ndef f():\n    {does}\n{line}\n");
    let guard = |does: &str| format!("try:\n        {does}");
    for (a, b, line, comment, at_line) in [
        (
            "a.py",
            "b.py",
            "    except Exception:",
            "  # noqa: BLE001",
            7,
        ),
        ("a.py", "b.py", "    return result", "  # type: ignore", 6),
        ("a.py", "b.py", "    return value", "  # type: ignore", 6),
    ] {
        let does = |what: &str| {
            if line.contains("except") {
                guard(what)
            } else {
                what.to_owned()
            }
        };
        let rest = if line.contains("except") {
            "\n        log()"
        } else {
            ""
        };
        let text = |what: &str, comment: &str| py(&does(what), &format!("{line}{comment}{rest}"));
        let (read, send) = ("result = read()", "result = send()");
        let (bare_a, bare_b) = (text(read, ""), text(send, ""));
        let (with_a, with_b) = (text(read, comment), text(send, comment));
        let found = change(&[(a, &with_a), (b, &bare_b)], &[(a, &bare_a), (b, &with_b)]);
        if found != (at(b, at_line), vec![]) {
            wrong += &format!("{line}{comment}: {found:?}\n");
        }
        // The function moved with its comment.
        let found = change(
            &[(a, &with_a), (b, "Y = 1\n")],
            &[(a, "X = 1\n"), (b, &format!("Y = 1\n{with_a}"))],
        );
        if found != (vec![], vec![]) {
            wrong += &format!("moved {line}{comment}: {found:?}\n");
        }
    }
    // A handler that went with its code, and the same two lines after other code.
    let quiet = |does: &str| {
        format!(
            "def f():\n    try:\n        {does}\n    except Exception:  # noqa: BLE001\n        log()\n"
        )
    };
    let spoken = quiet("charge_card()").replace("  # noqa: BLE001", "");
    let found = change(
        &[("a.py", &quiet("return read_config()")), ("b.py", &spoken)],
        &[("a.py", "X = 1\n"), ("b.py", &quiet("charge_card()"))],
    );
    if found != (at("b.py", 4), vec![]) {
        wrong += &format!("after other code: {found:?}\n");
    }
    // What follows is the same, so it may have moved.
    let found = change(
        &[
            ("a.py", &quiet("return read_config()")),
            ("b.py", "Y = 1\n"),
        ],
        &[
            ("a.py", "X = 1\n"),
            ("b.py", &format!("Y = 1\n{}", quiet("charge_card()"))),
        ],
    );
    if found != (vec![], at("b.py", 5)) {
        wrong += &format!("in new code: {found:?}\n");
    }
    let new = |name: &str, attr: &str| {
        format!(
            "struct {name};\n\nimpl {name} {{\n{attr}    pub fn new() -> Self {{\n        {name}\n    }}\n}}\n"
        )
    };
    let allow = "    #[allow(clippy::new_without_default)]\n";
    let found = change(
        &[
            ("a.rs", &new("Reader", allow)),
            ("b.rs", &new("Sender", "")),
        ],
        &[
            ("a.rs", &new("Reader", "")),
            ("b.rs", &new("Sender", allow)),
        ],
    );
    if found != (at("b.rs", 4), vec![]) {
        wrong += &format!("new(): {found:?}\n");
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn a_block_without_an_end_is_one_for_the_whole_file() {
    let body = "import React from 'react';\nread(x);\n";
    let off = |rules: &str| format!("/* eslint-disable{rules} */\n{body}");
    for rules in ["", " no-eval"] {
        let found = change(
            &[("a.ts", &off(rules)), ("b.ts", body)],
            &[("a.ts", body), ("b.ts", &off(rules))],
        );
        assert_eq!(found, (at("b.ts", 1), vec![]));
        let found = change(&[("a.ts", &off(rules))], &[("c.ts", &off(rules))]);
        assert_eq!(found, (vec![], vec![]));
    }
}

#[test]
fn a_block_that_ends_later_is_told() {
    let text = |lines: &[&str]| lines.join("\n") + "\n";
    let (on, off) = (
        "/* eslint-disable no-eval */",
        "/* eslint-enable no-eval */",
    );
    let old = text(&[on, "read(x);", off, "send(y);", "post(z);"]);
    let py = ("# ruff: disable[E501]", "# ruff: enable[E501]");
    let old_py = text(&[py.0, "read(x)", py.1, "send(y)", "post(z)"]);
    let mut cases = Vec::new();
    for (new, says) in [
        (
            text(&[on, "read(x);", "send(y);", "post(z);", off]),
            Tells(1),
        ),
        (
            text(&[on, "read(x);", "send(y);", off, "post(z);"]),
            Tells(1),
        ),
        (text(&[on, "read(x);", "send(y);", "post(z);"]), Tells(1)),
        // New code in it, and an end that went with all that came after it.
        (
            text(&[on, "read(x);", "read(w);", off, "send(y);", "post(z);"]),
            Nothing,
        ),
        (text(&[on, "read(x);"]), Nothing),
        (
            text(&["read(x);", on, off, "send(y);", "post(z);"]),
            Nothing,
        ),
        // The end of another rule is none.
        (
            text(&[
                on,
                "read(x);",
                "/* eslint-enable no-var */",
                "send(y);",
                "post(z);",
                off,
            ]),
            Tells(1),
        ),
    ] {
        cases.push((old.clone(), new, says));
    }
    let tooled = |path: &str, cases: &[(String, String, Says)]| {
        for (old, new, says) in cases {
            let want = match says {
                Breaks(line) => (at(path, *line), vec![]),
                Tells(line) => (vec![], at(path, *line)),
                Nothing => (vec![], vec![]),
            };
            assert_eq!(change(&[(path, old)], &[(path, new)]), want, "{new}");
        }
    };
    tooled("a.ts", &cases);
    let new = text(&[py.0, "read(x)", "send(y)", "post(z)", py.1]);
    tooled("a.py", &[(old_py, new, Tells(1))]);
}

#[test]
fn a_reason_and_a_new_layout_name_no_more_rules() {
    let of = |attr: &str| format!("mod x;\n\n{attr}\nfn read() {{}}\n");
    let wrong: Vec<_> = [
        (
            "#[allow(dead_code)]",
            "#[allow(dead_code, reason = \"used by the macro\")]",
        ),
        (
            "#[allow(dead_code)]",
            "#[expect(dead_code, reason = \"used, by the macro\")]",
        ),
        (
            "#[allow(clippy::too_many_arguments)]",
            "#[allow(\n    clippy::too_many_arguments,\n    reason = \"each one is a column (of the table)\"\n)]",
        ),
        (
            "#[allow(\n    dead_code,\n    unused_variables\n)]",
            "#[allow(dead_code)]",
        ),
    ]
    .into_iter()
    .filter(|(old, new)| {
        change(&[("a.rs", &of(old))], &[("a.rs", &of(new))]) != (vec![], vec![])
    })
    .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
    // One rule more in many lines is one more.
    let more = "#[allow(\n    dead_code,\n    unused_variables,\n    reason = \"x\"\n)]";
    let found = change(
        &[("a.rs", &of("#[allow(dead_code)]"))],
        &[("a.rs", &of(more))],
    );
    assert_eq!(found, (at("a.rs", 3), vec![]));
}

#[test]
fn a_suppression_that_becomes_narrower_is_right() {
    let mut wrong = String::new();
    let mut says = |path: &str, old: &str, new: &str, want: (Places, Places)| {
        let found = change(&[(path, old)], &[(path, new)]);
        if found != want {
            wrong += &format!("{path}:\n{new}{found:?}\n\n");
        }
    };
    let nothing = || (vec![], vec![]);
    let lines = "import fs from 'fs';\nread(x);\nsend(y);\nlet total = 1;\nconsole.log(total);\n";
    let next = |how: &str| lines.replace("console", &format!("{how}\nconsole"));
    let block = format!("/* eslint-disable no-console */\n{lines}");
    says(
        "a.ts",
        &block,
        &next("// eslint-disable-next-line no-console"),
        nothing(),
    );
    says(
        "a.ts",
        &block,
        &next("// eslint-disable-next-line no-eval"),
        (at("a.ts", 5), vec![]),
    );
    let checked = format!("// @ts-nocheck\n{lines}");
    says("a.ts", &checked, &next("// @ts-expect-error"), nothing());
    // The block ended before this line.
    let ended = lines.replace(
        "read(x);\n",
        "/* eslint-disable no-console */\nread(x);\n/* eslint-enable no-console */\n",
    );
    says(
        "a.ts",
        &ended,
        &next("// eslint-disable-next-line no-console"),
        (at("a.ts", 5), vec![]),
    );

    let py = "import os\n\n\ndef f():\n    return go(1)\n";
    let file = format!("# ruff: noqa: E501\n{py}");
    says(
        "a.py",
        &file,
        &py.replace("(1)", "(1)  # noqa: E501"),
        nothing(),
    );
    let two = py
        .replace("(1)", "(1)  # noqa: E501")
        .replace("def f():", "def f():  # noqa: E501");
    says("a.py", &file, &two, nothing());
    says(
        "a.py",
        &file,
        &py.replace("(1)", "(1)  # noqa: F401"),
        (at("a.py", 5), vec![]),
    );

    let rust = "mod x;\n\nfn read() {}\n\nfn send() {}\n";
    let all = format!("#![allow(dead_code)]\n{rust}");
    says(
        "a.rs",
        &all,
        &rust.replace("fn send", "#[allow(dead_code)]\nfn send"),
        nothing(),
    );
    // From a module to one function of it.
    let module =
        "#[allow(dead_code)]\nmod x {\n    fn read() {}\n\n    fn send() {}\n}\n\nfn post() {}\n";
    let bare = module.replace("#[allow(dead_code)]\n", "");
    says(
        "a.rs",
        module,
        &bare.replace("    fn send", "    #[allow(dead_code)]\n    fn send"),
        nothing(),
    );
    says(
        "a.rs",
        module,
        &bare.replace("fn post", "#[allow(dead_code)]\nfn post"),
        (at("a.rs", 7), vec![]),
    );
    assert!(wrong.is_empty(), "{wrong}");
}
