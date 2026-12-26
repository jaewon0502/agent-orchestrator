//! Handlers that lose what they said of the error, with more than that line changed.

use super::*;

const RULE: &str = "exception_swallowed";

#[test]
fn a_handler_that_lost_its_report_is_known_when_its_error_lost_its_name() {
    let py = |head: &str, body: &str| {
        format!("def load():\n    try:\n        return read()\n    except {head}:\n{body}")
    };
    let cases = [
        (
            py("Exception as e", "        log(e)\n        return None\n"),
            py("Exception", "        return None\n"),
            Tells(4),
        ),
        (
            py("Exception as e", "        log(e)\n"),
            py("Exception", "        pass\n"),
            Breaks(4),
        ),
        // It never said anything.
        (
            py("Exception as e", "        return None\n"),
            py("Exception", "        return None\n"),
            Nothing,
        ),
    ];
    all_say(RULE, "src/a.py", &cases);

    let js = |head: &str, body: &str| format!("try {{\n  go();\n}} {head} {{\n{body}}}\n");
    let cases = [
        (
            js("catch (e)", "  report(e);\n  return null;\n"),
            js("catch", "  return null;\n"),
            Tells(3),
        ),
        (
            js("catch (e)", "  report(e);\n"),
            js("catch", ""),
            Breaks(3),
        ),
        (
            js("catch (e)", "  report(e);\n  return null;\n"),
            js("catch (_e)", "  return null;\n"),
            Tells(3),
        ),
    ];
    all_say(RULE, "src/a.ts", &cases);

    let arm = |head: &str, body: &str| {
        format!(
            "fn f() {{\n    match g() {{\n        Ok(n) => h(n),\n        {head} => {{\n{body}        }}\n    }}\n}}\n"
        )
    };
    let rust = |line: &str| format!("fn f() {{\n    {line}\n}}\n");
    let says = "            log(e);\n";
    let cases = [
        (arm("Err(e)", says), arm("Err(_e)", ""), Breaks(4)),
        (arm("Err(e)", says), arm("Err(_)", ""), Breaks(4)),
        (arm("Err(e)", says), arm("Err(..)", ""), Breaks(4)),
        (
            rust("if let Err(e) = save() { report(e); }"),
            rust("if let Err(_e) = save() {}"),
            Breaks(2),
        ),
        // An arm without a block.
        (
            arm("Err(e)", says).replace("{\n            log(e);\n        }", "log(e),"),
            arm("Err(_)", ""),
            Breaks(4),
        ),
        // New ones may be right.
        (rust("h();"), rust("if let Err(_e) = save() {}"), Tells(2)),
        (
            rust("if let Err(e) = save() { report(e); }"),
            rust("if let Err(_e) = send() {}"),
            Tells(2),
        ),
    ];
    all_say(RULE, "src/a.rs", &cases);
}

#[test]
fn handlers_that_are_written_again_together_are_told_apart() {
    let one = |name: &str, does: &str, then: &str| {
        format!("def {name}():\n  try:\n    {does}\n  except Exception:\n    {then}\n")
    };
    let wide = |text: &str| text.replace("  ", "    ");
    let old = one("load", "read()", "log()") + &one("send", "post()", "pass");
    // The whole file has another layout now, and one of them was silent before.
    all_say(RULE, "src/a.py", &[(old.clone(), wide(&old), Nothing)]);
}

#[test]
fn a_comment_in_a_handler_says_nothing_of_what_it_is_about() {
    let (a, b) = ("src/a.py", "src/b.py");
    let code = |name: &str, does: &str, handler: &str| {
        format!("def {name}():\n    try:\n        {does}\n{handler}")
    };
    for handler in [
        "    except Exception:  # noqa: BLE001\n        pass\n",
        "    except Exception:\n        pass  # best effort\n",
    ] {
        let quiet = code("load", "return read_config()", handler);
        let spoken = "    except Exception:\n        log()\n";
        let other = code("charge", "charge_card()", spoken);
        let found = found_in(
            &[(a, &quiet), (b, &other)],
            &[
                (a, "X = 1\n"),
                (b, &code("charge", "charge_card()", handler)),
            ],
        );
        let of_rule =
            |all: Places| -> Places { all.into_iter().filter(|(rule, ..)| rule == RULE).collect() };
        assert_eq!(
            (of_rule(found.0), of_rule(found.1)),
            (vec![(RULE.to_owned(), b.to_owned(), 4)], vec![]),
            "{handler}"
        );
        // With its code it moved.
        let found = found_in(
            &[(a, &quiet), (b, &other)],
            &[(a, "X = 1\n"), (b, &(other.clone() + &quiet))],
        );
        assert_eq!(found, (vec![], vec![]), "{handler}");
    }
    let js = |does: &str| format!("try {{\n  {does};\n}} catch {{ // ignore\n}}\n");
    let found = found_in(
        &[
            ("src/a.ts", &js("readConfig()")),
            ("src/b.ts", "let i = 1;\n"),
        ],
        &[
            ("src/a.ts", "let j = 1;\n"),
            ("src/b.ts", &js("chargeCard()")),
        ],
    );
    let at = vec![(RULE.to_owned(), "src/b.ts".to_owned(), 3)];
    assert_eq!(found, (at, vec![]));
}
