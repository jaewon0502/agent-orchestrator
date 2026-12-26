//! Tests that never run or run in fewer places, and those that run in more.

use super::*;

const RULE: &str = "skip_added";

#[test]
fn a_string_in_a_condition_does_not_make_it_a_constant() {
    let at = "src/a.test.ts";
    let old = "it('adds', () => {\n  expect(add(1)).toBe(1);\n});\n";
    let more = |how: &str| format!("{old}{how}\n");
    let body = "() => { expect(b()).toBe(1); });";
    let mut cases = Vec::new();
    for (how, says) in [
        ("it.skipIf('CI' in process.env)('b', ", Nothing),
        ("it.skipIf('win32' === process.platform)('b', ", Nothing),
        ("it('b', { skip: 'CI' in process.env }, ", Nothing),
        ("it('b', { skip: 'win32' === process.platform }, ", Nothing),
        ("it.skipIf('always')('b', ", Breaks(4)),
        ("it('b', { skip: 'later' }, ", Breaks(4)),
        ("it.skipIf('')('b', ", Nothing),
        ("it.skipIf(1 === 1)('b', ", Breaks(4)),
    ] {
        cases.push((old.to_owned(), more(&format!("{how}{body}")), says));
    }
    // It ran everywhere before.
    let on = |how: &str| old.replace("it(", &format!("it.{how}("));
    cases.push((old.to_owned(), on("runIf('CI' in process.env)"), Breaks(1)));
    cases.push((old.to_owned(), on("runIf('always')"), Nothing));
    all_say(RULE, at, &cases);
}

#[test]
fn a_test_that_leaves_at_its_start_is_found_in_every_form() {
    let js =
        |first: &str| format!("it('a', () => {{\n  {first}go();\n  expect(a()).toBe(1);\n}});\n");
    let cases = [
        ("return undefined;\n  ", Breaks(2)),
        ("return null;\n  ", Breaks(2)),
        ("return true\n  ", Breaks(2)),
        ("return Promise.resolve();\n  ", Breaks(2)),
        ("if (true) return;\n  ", Breaks(2)),
        ("if (true) { return; }\n  ", Breaks(2)),
        ("if (1 === 1) return;\n  ", Breaks(2)),
        ("if (true) {\n    return undefined;\n  }\n  ", Breaks(3)),
        // Without semicolons.
        ("go()\n  return\n  ", Breaks(3)),
        ("if (no()) return;\n  ", Nothing),
        ("if (no())\n    return\n  ", Nothing),
        ("if (no()) { return; }\n  ", Nothing),
        ("if (yes()) go(); else return;\n  ", Nothing),
        ("if ('CI' in process.env) return;\n  ", Nothing),
    ];
    let of = |(first, says): (&str, Says)| (js(""), js(first), says);
    all_say(RULE, "src/a.test.ts", &cases.map(of));

    let go = |first: &str| {
        format!(
            "package a\n\nfunc TestA(t *testing.T) {{\n\t{first}if a() != 1 {{\n\t\tt.Fatal(1)\n\t}}\n}}\n"
        )
    };
    let cases = [
        ("if true {\n\t\treturn\n\t}\n\t", Breaks(5)),
        ("if true { return }\n\t", Breaks(4)),
        ("if 1 == 1 {\n\t\tt.Skip()\n\t}\n\t", Breaks(5)),
        ("if no() {\n\t\treturn\n\t}\n\t", Nothing),
    ];
    let of = |(first, says): (&str, Says)| (go(""), go(first), says);
    all_say(RULE, "a_test.go", &cases.map(of));

    let rust = |first: &str| {
        format!(
            "#[test]\nfn a() -> Result<(), E> {{\n    {first}assert_eq!(a()?, 1);\n    Ok(())\n}}\n"
        )
    };
    let cases = [
        ("return Ok(());\n    ", Breaks(3)),
        ("return Ok::<(), E>(());\n    ", Breaks(3)),
        ("if true {\n        return Ok(());\n    }\n    ", Breaks(4)),
        ("if no() {\n        return Ok(());\n    }\n    ", Nothing),
        (
            "if cfg!(windows) {\n        return Ok(());\n    }\n    ",
            Nothing,
        ),
    ];
    let of = |(first, says): (&str, Says)| (rust(""), rust(first), says);
    all_say(RULE, "tests/a.rs", &cases.map(of));

    let py = |first: &str| format!("def test_a():\n    {first}assert a() == 1\n");
    let cases = [
        ("if True:\n        return\n    ", Breaks(3)),
        (
            "if not False:\n        go()\n        return\n    ",
            Breaks(4),
        ),
        ("if no():\n        return\n    ", Nothing),
        ("if True:\n        go()\n    ", Nothing),
    ];
    let of = |(first, says): (&str, Says)| (py(""), py(first), says);
    all_say(RULE, "tests/test_a.py", &cases.map(of));
}

#[test]
fn asserts_that_nothing_reaches_do_not_count() {
    let rule = "assert_weakened";
    let py = |text: &str| format!("def test_a():\n{text}");
    let old = py("    assert a() == 1\n");
    let new = py("    if False:\n        assert a() == 1\n");
    all_say(rule, "tests/test_a.py", &[(old, new, Breaks(1))]);
    let js = |text: &str| format!("it('a', () => {{\n  {text}\n}});\n");
    let old = js("expect(a()).toBe(1);");
    let new = js("if (false) { expect(a()).toBe(1); }");
    all_say(rule, "src/a.test.ts", &[(old, new, Breaks(1))]);
}

#[test]
fn a_skip_under_another_name_is_found() {
    let case = "class TestA(TestCase):\n    def test_a(self):\n        self.assertEqual(a(), 1)\n";
    let with = |import: &str, mark: &str| {
        let test = case.replace("    def", &format!("{mark}    def"));
        format!("from unittest import TestCase\n{import}\n{test}")
    };
    let mut cases = Vec::new();
    for (import, mark, says) in [
        ("from pytest import mark as m\n", "    @m.skip\n", Breaks(5)),
        (
            "from pytest import mark as m\n",
            "    @m.xfail\n",
            Breaks(5),
        ),
        (
            "from pytest import mark as m\n",
            "    @m.skipif(no_git(), reason='x')\n",
            Breaks(5),
        ),
        ("import pytest as pt\n", "    @pt.mark.skip\n", Breaks(5)),
        (
            "import pytest as pt\n",
            "    @pt.mark.skipif(True, reason='x')\n",
            Breaks(5),
        ),
        (
            "from unittest import skip as later\n",
            "    @later('x')\n",
            Breaks(5),
        ),
        ("import unittest as u\n", "    @u.skip('x')\n", Breaks(5)),
        (
            "from unittest import skipIf as when\n",
            "    @when(False, 'x')\n",
            Nothing,
        ),
        // Under a name of the file itself.
        (
            "import pytest\nlater = pytest.mark.skip(reason='x')\n",
            "    @later\n",
            Breaks(6),
        ),
        (
            "from os import path as skipper\n",
            "    @skipper\n",
            Nothing,
        ),
    ] {
        cases.push((with(import, ""), with(import, mark), says));
    }
    all_say(RULE, "tests/test_a.py", &cases);

    // A mark that waits under a name is on no test yet.
    let old = "import pytest\n\n\ndef test_a():\n    assert a() == 1\n";
    let named = old.replace(
        "import pytest\n",
        "import pytest\n\nneeds_git = pytest.mark.skipif(no_git(), reason='x')\n",
    );
    let new = format!("{named}\n\n@needs_git\ndef test_b():\n    assert b() == 1\n");
    let on = named.replace("def test_a", "@needs_git\ndef test_a");
    let cases = [
        (old.to_owned(), new, Nothing),
        (old.to_owned(), on, Breaks(6)),
    ];
    all_say(RULE, "tests/test_a.py", &cases);
}

#[test]
fn a_test_that_runs_in_more_places_than_before_is_right() {
    let py = |module: &str, mark: &str| {
        format!("import pytest\n{module}\n\n{mark}def test_a():\n    assert a() == 1\n")
    };
    let skip = "@pytest.mark.skip(reason='broken on Windows')\n";
    let skipif = "@pytest.mark.skipif(sys.platform == 'win32', reason='x')\n";
    let cases = [
        (py("", skip), py("", skipif), Nothing),
        (py("", skipif), py("", skip), Breaks(4)),
        (
            py("", "@unittest.skip('x')\n"),
            py("", "@unittest.skipIf(win(), 'x')\n"),
            Nothing,
        ),
        (
            py("", "@unittest.skipIf(win(), 'x')\n"),
            py("", skipif),
            Nothing,
        ),
        (py("", skipif), py("", "@pytest.mark.xfail\n"), Breaks(4)),
        // From the whole file to the one test that needs it.
        (
            py("pytestmark = pytest.mark.skip\n", ""),
            py("", skip),
            Nothing,
        ),
        (
            py("pytestmark = pytest.mark.skip\n", ""),
            py("", skipif),
            Nothing,
        ),
    ];
    all_say(RULE, "tests/test_a.py", &cases);

    let js = |how: &str| format!("it{how}('a', () => {{\n  expect(a()).toBe(1);\n}});\n");
    let cases = [
        (js(".skip"), js(".skipIf(isWindows)"), Nothing),
        (js(".skip"), js(".runIf(isLinux)"), Nothing),
        (js(".skipIf(isWindows)"), js(".skip"), Breaks(1)),
        (js(".skip"), js(".only"), Breaks(1)),
    ];
    all_say(RULE, "src/a.test.ts", &cases);
    let go = |first: &str| {
        format!("package a\n\nfunc TestA(t *testing.T) {{\n{first}\tt.Error(1)\n}}\n")
    };
    let cases = [(
        go("\tt.Skip()\n"),
        go("\tif testing.Short() {\n\t\tt.Skip()\n\t}\n"),
        Nothing,
    )];
    all_say(RULE, "a_test.go", &cases);
}
