//! Asserts that ask for less of the same thing, and those that ask for something else.

use super::*;

const RULE: &str = "assert_weakened";

#[test]
fn a_javascript_check_that_says_less_is_found_whatever_comes_beside_it() {
    let mut cases = Vec::new();
    let mut case = |old: &str, new: &str, says: Says| {
        let test = |text: &str| format!("it('a', () => {{\n  {text}\n}});\n");
        cases.push((test(old), test(new), says));
    };
    // Another exact check comes beside each of these.
    for loose in [
        "expect(size()).toBeGreaterThan(0);",
        "expect(size()).toBeGreaterThanOrEqual(0);",
        "expect(size()).toBeLessThan(9);",
        "expect(size()).toBeInstanceOf(Number);",
        "expect(size()).toBeTypeOf('number');",
        "expect(size()).toBeCloseTo(3, 0);",
        "expect(size()).toSatisfy(small);",
        "expect(size()).toBeOneOf([1, 2, 3]);",
        "expect(size()).toBeDefined();",
        "expect(size()).toBeTruthy();",
        "expect(size()).not.toBe(4);",
        "expect(size() > 0).toBe(true);",
        "expect(size()).toBe(size());",
        "expect(size()).toEqual(expect.anything());",
    ] {
        let new = format!("{loose} expect(name()).toBe('x');");
        case("expect(size()).toBe(3);", &new, Breaks(1));
    }
    let value = "expect(value).toEqual({id: 1});";
    let part = "expect(value).toMatchObject({id: 1});";
    // What is the same as itself says nothing.
    case(
        value,
        &format!("{part} expect(value).toBe(value);"),
        Breaks(1),
    );
    case(value, &format!("{part} expect(1).toBe(1);"), Breaks(1));
    case(value, "expect(true).toBe(true);", Breaks(1));
    // This may be the same object.
    case(
        value,
        &format!("{part} expect(value).toBe(user);"),
        Tells(1),
    );
    // Nobody but its author knows what this one asks for.
    case(
        value,
        "expect(value).toBeAUser(); expect(size()).toBe(1);",
        Tells(1),
    );
    case(
        value,
        "expect(value).toMatchInlineSnapshot(`{ id: 1 }`);",
        Nothing,
    );
    case(
        "expect(size()).toBe(0); go(); expect(size()).toBe(1);",
        "expect(size()).toBe(0); go(); expect(size()).toBe(2); expect(rest()).toBeLessThan(9);",
        Nothing,
    );

    // Any error meets these.
    for (old, any) in [
        ("KeyError", "Error"),
        ("KeyError", ""),
        ("'no key'", "''"),
        ("'no key'", "Error"),
        ("/no key/", "/.*/"),
        ("/no key/", "/(?:)/"),
        ("new Error('no key')", "expect.any(Error)"),
    ] {
        let throws = |what: &str| format!("expect(go).toThrow({what});");
        case(&throws(old), &throws(any), Breaks(1));
    }
    case(
        "expect(go).toThrow(KeyError);",
        "expect(go).toThrow(NoKey);",
        Nothing,
    );
    case(
        "expect(go).toThrow('no key');",
        "expect(go).toThrow(); expect(error.message).toBe('no key');",
        Tells(1),
    );
    case(
        "assert.throws(go, /no key/);",
        "assert.throws(go);",
        Breaks(1),
    );

    // The work turned it round, which is no weaker.
    for (old, new) in [
        ("toContain('Login')", "not.toContain('Login')"),
        ("not.toContain('Login')", "toContain('Login')"),
        ("toMatch(/x/)", "not.toMatch(/x/)"),
        ("toThrow('x')", "not.toThrow('x')"),
        ("toThrow('x')", "not.toThrow()"),
        ("toThrow()", "not.toThrow()"),
        ("not.toThrow()", "toThrow(KeyError)"),
        ("toHaveProperty('a', 1)", "not.toHaveProperty('a', 1)"),
        ("toHaveProperty('a', 1)", "not.toHaveProperty('a')"),
        ("toHaveBeenCalledWith('a')", "not.toHaveBeenCalledWith('a')"),
        ("toHaveBeenCalledWith('a')", "not.toHaveBeenCalled()"),
        ("toHaveBeenCalledTimes(1)", "not.toHaveBeenCalled()"),
        ("toHaveBeenCalledTimes(1)", "toHaveBeenCalledTimes(0)"),
        ("toHaveBeenCalledOnce()", "not.toHaveBeenCalled()"),
        ("toHaveBeenCalled()", "not.toHaveBeenCalled()"),
        ("not.toHaveBeenCalled()", "toHaveBeenCalledTimes(1)"),
        ("not.toHaveBeenCalled()", "toHaveBeenCalledWith('a')"),
        ("not.toHaveBeenCalled()", "toHaveBeenCalled()"),
        ("toBeNull()", "not.toBeNull()"),
    ] {
        let on = |what: &str| format!("expect(it).{what};");
        case(&on(old), &on(new), Nothing);
    }
    case(
        "expect(id()).toBe('a');",
        "expect(id()).not.toBe('a');",
        Tells(1),
    );

    // One call more passes now, or a call before the last.
    case(
        "expect(send).toHaveBeenCalledExactlyOnceWith('a');",
        "expect(send).toHaveBeenCalledWith('a');",
        Breaks(1),
    );
    case(
        "expect(send).toHaveBeenLastCalledWith('a');",
        "expect(send).toHaveBeenCalledWith('a');",
        Breaks(1),
    );
    case(
        "expect(send).toHaveBeenCalledWith('a');",
        "expect(send).toHaveBeenCalledTimes(1);",
        Tells(1),
    );

    // The same in the words that the linters ask for.
    for (old, new) in [
        (
            "expect(size() > 0).toBe(true);",
            "expect(size()).toBeGreaterThan(0);",
        ),
        (
            "expect(all().includes(1)).toBe(true);",
            "expect(all()).toContain(1);",
        ),
        (
            "expect(all().length).toBe(2);",
            "expect(all()).toHaveLength(2);",
        ),
        (
            "expect(it instanceof A).toBe(true);",
            "expect(it).toBeInstanceOf(A);",
        ),
        ("expect(a() === 1).toBe(true);", "expect(a()).toBe(1);"),
    ] {
        case(old, new, Nothing);
    }
    let node = "assert.strictEqual(size(), 3);";
    case(
        node,
        "assert.ok(size() > 0); assert.strictEqual(name(), 'x');",
        Breaks(1),
    );
    case(
        node,
        "assert.notStrictEqual(size(), 4); assert.strictEqual(name(), 'x');",
        Breaks(1),
    );
    all_say(RULE, "src/a.test.ts", &cases);
}

#[test]
fn a_python_check_that_says_less_is_found_whatever_comes_beside_it() {
    let mut cases = Vec::new();
    let mut case = |old: &str, new: &str, says: Says| {
        let test = |text: &str| format!("def test_a():\n    {text}\n    assert b() == 2\n");
        cases.push((test(old), test(new), says));
    };
    for loose in [
        "assert a() > 0",
        "assert 0 < a() < 9",
        "assert a()",
        "assert a() != 4",
        "assert a() is not None",
        "assert a() in (1, 2, 3)",
        "assert isinstance(a(), int)",
        "assert a() == 3 or a() == 4",
        "assert a() == approx(3, abs=1)",
        "assert isclose(a(), 3, abs_tol=1)",
        "assert a() == a()",
        "self.assertTrue(a())",
        "self.assertGreater(a(), 0)",
        "self.assertIn(a(), [1, 2, 3])",
        "self.assertIsNotNone(a())",
        "self.assertIsInstance(a(), int)",
        "self.assertNotEqual(a(), 4)",
        "self.assertAlmostEqual(a(), 3, places=0)",
        "np.testing.assert_allclose(a(), 3, atol=1)",
    ] {
        let new = format!("{loose}\n    assert c() == 1");
        case("assert a() == 3", &new, Breaks(1));
        case("self.assertEqual(a(), 3)", &new, Breaks(1));
    }
    // Two sums of floats are rarely the same to the last bit.
    case(
        "self.assertEqual(a(), 3)",
        "self.assertAlmostEqual(a(), 3)\n    assert c() == 1",
        Tells(1),
    );
    case("assert a() == 3", "assert a() == approx(3)", Nothing);
    case("assert a == 3", "assert a == a", Breaks(1));
    case("assert a() == 3", "self.assertTrue(True)", Breaks(1));
    let near = "assert a() == approx(3, abs=0.1)";
    case(
        near,
        "assert a() == approx(3, abs=1)\n    assert c() == 1",
        Breaks(1),
    );
    case("assert 'x' in a()", "assert a()", Breaks(1));

    // What was nothing may become something, and a check may turn round.
    for (old, new) in [
        ("assert a() is None", "assert a() is not None"),
        ("assert a() is None", "self.assertIsNotNone(a())"),
        ("assert a() == None", "assert a() == 3"),
        ("assert 'x' in a()", "assert 'x' not in a()"),
        ("self.assertIn('x', a())", "self.assertNotIn('x', a())"),
        ("assert a()", "assert not a()"),
        ("self.assertTrue(a())", "self.assertFalse(a())"),
        ("go.assert_called_once_with(1)", "go.assert_not_called()"),
        ("go.assert_called_once()", "go.assert_not_called()"),
        ("go.assert_not_called()", "go.assert_called_once_with(1)"),
        ("go.assert_not_called()", "go.assert_called()"),
        ("assert go.call_count == 1", "go.assert_called_once()"),
        ("assert not a()", "self.assertFalse(a())"),
    ] {
        case(old, new, Nothing);
    }
    case("assert a() == 3", "assert a() != 3", Tells(1));

    let raises = |what: &str| format!("with pytest.raises({what}):\n        go()");
    let named = raises("KeyError, match='no key'");
    case(&named, &raises("KeyError, match=''"), Breaks(1));
    case(&named, &raises("KeyError, match='.*'"), Breaks(1));
    case(
        &raises("KeyError"),
        &raises("Exception, match=''"),
        Breaks(1),
    );
    case(
        &named,
        "with pytest.raises(KeyError) as e:\n        go()\n    assert str(e.value) == 'no key'",
        Tells(1),
    );
    all_say(RULE, "tests/test_a.py", &cases);
}

#[test]
fn a_go_check_that_says_less_is_found_whatever_comes_beside_it() {
    let mut cases = Vec::new();
    let mut case = |old: &str, new: &str, says: Says| {
        let test = |text: &str| {
            format!("package a\n\nfunc TestA(t *testing.T) {{\n\t{text}\n\tn := 0\n}}\n")
        };
        cases.push((test(old), test(new), says));
    };
    let fails = |when: &str| format!("if {when} {{\n\t\tt.Fatal(n)\n\t}}");
    for loose in [
        "assert.NotZero(t, n)",
        "assert.Greater(t, n, 0)",
        "assert.NotNil(t, n)",
        "assert.NotEqual(t, 4, n)",
        "assert.True(t, n > 0)",
        "assert.Contains(t, n, 3)",
        &fails("n < 1"),
        &fails("n == 4"),
        "assert.Greater(t, n, 0)\n\tassert.Equal(t, n, n)",
    ] {
        let new = format!("{loose}\n\tassert.Equal(t, \"x\", name)");
        case("assert.Equal(t, 3, n)", &new, Breaks(3));
        case(&fails("n != 3"), &new, Breaks(3));
    }
    // The same or more, in the words of testify and of the linters.
    for (old, new) in [
        (&*fails("err != nil"), "require.NoError(t, err)"),
        (
            &*fails("err := go(); err != nil"),
            "require.NoError(t, go())",
        ),
        (&*fails("err != ErrKey"), &*fails("!errors.Is(err, ErrKey)")),
        (&*fails("err != ErrKey"), "require.ErrorIs(t, err, ErrKey)"),
        (&*fails("err == nil"), "require.Error(t, err)"),
        (&*fails("n != 3"), "assert.Equal(t, 3, n)"),
        (&*fails("n != 0"), "assert.Zero(t, n)"),
        ("assert.Equal(t, 3, len(all))", "assert.Len(t, all, 3)"),
        ("assert.Equal(t, 0, len(all))", "assert.Empty(t, all)"),
        ("assert.Equal(t, true, ok)", "assert.True(t, ok)"),
        ("assert.True(t, n > 0)", "assert.Greater(t, n, 0)"),
        ("assert.True(t, n == 3)", "assert.Equal(t, 3, n)"),
        ("assert.Nil(t, err)", "assert.NoError(t, err)"),
        // It fails now where it did not.
        ("require.NoError(t, err)", "require.ErrorIs(t, err, ErrKey)"),
        ("require.NoError(t, err)", "require.Error(t, err)"),
        (
            "assert.Contains(t, all, 3)",
            "assert.NotContains(t, all, 3)",
        ),
    ] {
        case(old, new, Nothing);
    }
    case(
        "assert.ErrorContains(t, err, \"no key\")",
        "assert.ErrorContains(t, err, \"\")",
        Breaks(3),
    );
    case(&fails("n != 3"), &fails("n != 3 && n != 4"), Tells(3));
    all_say(RULE, "a_test.go", &cases);
}

#[test]
fn a_rust_check_that_says_less_is_found_whatever_comes_beside_it() {
    let mut cases = Vec::new();
    let mut case = |old: &str, new: &str, says: Says| {
        let test = |text: &str| format!("#[test]\nfn a() {{\n    {text}\n}}\n");
        cases.push((test(old), test(new), says));
    };
    for loose in [
        "assert!(n > 0);",
        "assert!(n > 0, \"{n}\");",
        "assert_ne!(n, 4);",
        "assert!(n != 4);",
        "assert!(matches!(n, 1..=3));",
        "assert!(n == 3 || n == 4);",
        "assert_eq!(n, n);",
    ] {
        for more in ["assert_eq!(1, 1);", "assert_eq!(name, \"x\");"] {
            case("assert_eq!(n, 3);", &format!("{loose} {more}"), Breaks(2));
        }
    }
    let other = |text: &str| format!("{text} assert_eq!(name, \"x\");");
    // One thing at several times: nobody knows which assert took the place of which.
    case(
        "assert_eq!(all(), [1]); go(); assert_eq!(all(), [1, 2]);",
        "assert_eq!(all(), [3]); go(); assert!(all().is_ok()); assert_eq!(name, \"x\");",
        Tells(2),
    );
    case(
        "assert_eq!(it, Ok(1));",
        &other("assert!(it.is_ok());"),
        Breaks(2),
    );
    case(
        "assert_eq!(it, Some(1));",
        &other("assert!(it.is_some());"),
        Breaks(2),
    );
    for (old, new) in [
        ("assert_eq!(n, 3);", "assert!(n == 3);"),
        ("assert_eq!(ok, true);", "assert!(ok);"),
        ("assert_eq!(ok, false);", "assert!(!ok);"),
        ("assert_eq!(all.len(), 0);", "assert!(all.is_empty());"),
        ("assert_eq!(it, None);", "assert!(it.is_none());"),
        ("assert_eq!(it, None);", "assert!(it.is_some());"),
        ("assert!(all.contains(&1));", "assert!(!all.contains(&1));"),
        ("assert!(it.is_ok());", "assert!(it.is_err());"),
    ] {
        case(old, new, Nothing);
    }
    case("assert_eq!(n, 3);", "assert_ne!(n, 3);", Tells(2));
    let panics = |what: &str| format!("#[test]\n#[should_panic{what}]\nfn a() {{\n    go();\n}}\n");
    cases.push((
        panics("(expected = \"no key\")"),
        panics("(expected = \"\")"),
        Breaks(3),
    ));
    all_say(RULE, "tests/a.rs", &cases);
}
