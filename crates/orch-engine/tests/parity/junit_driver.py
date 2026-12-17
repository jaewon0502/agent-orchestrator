"""Python side of the JUnit parity test (crates/orch-engine/tests/junit_parity.rs).

Builds seeded cases and prints, as JSON, each with the frozen reference's answer:
- raw XML documents, well formed or broken on purpose, with ElementTree's tree or a refusal
  (the documents the reference's byte checks refuse are left out: they never reach expat);
- JUnit files in every supported format, with the reference's report or the kind of error;
- pytest terminal output against a report (``pytest_output_problem``), deselected counts
  and import errors;
- expat's name characters (with the XML 1.0 fifth edition's, which the Rust reader follows), the
  Python and expat versions, and the characters ``str.isdigit`` accepts that ``int()`` refuses.

Usage: python3 -I junit_driver.py <repository>/src
"""

from __future__ import annotations

import bisect
import json
import pyexpat
import random
import re
import sys
import unicodedata
import xml.etree.ElementTree as ET

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch.checks import junit as j  # noqa: E402

rng = random.Random(20261211)

# expat 2.8.5 refuses an XML declaration whose version is not 1.[0-9]+ (2.8.3 an empty one);
# an older expat accepts any. The Rust reader follows the newer expat, so with an older one
# the driver applies that rule itself: such a document is a refusal.
OLD_EXPAT = pyexpat.version_info < (2, 8, 5)
XML_DECL_VERSION = re.compile(rb"<\?xml[ \t\r\n]+version[ \t\r\n]*=[ \t\r\n]*([\"'])([^\"']*)\1")


def bad_version(checked: bytes) -> bool:
    """Whether an older expat accepts ``checked``'s XML declaration only because it is old."""
    m = XML_DECL_VERSION.match(checked)
    return OLD_EXPAT and m is not None and re.fullmatch(rb"1\.[0-9]+", m.group(2)) is None


def merged(rs: list[tuple[int, int]]) -> list[list[int]]:
    """Sorted inclusive ranges with touching ones joined, ``:`` left out as the reader does."""
    out: list[list[int]] = []
    for a, b in sorted(rs):
        for lo, hi in ((a, min(b, 0x39)), (max(a, 0x3B), b)) if a <= 0x3A <= b else ((a, b),):
            if lo > hi:
                continue
            if out and lo <= out[-1][1] + 1:
                out[-1][1] = max(out[-1][1], hi)
            else:
                out.append([lo, hi])
    return out


# XML 1.0 fifth edition, productions [4] NameStartChar and [4a] NameChar. expat 2.11.0 (in
# CPython 3.15.3) checks names against these, outside the Basic Multilingual Plane too; an
# older one (2.7.4 in CPython 3.15.2) against its own smaller table from before the fifth
# edition, which these contain. The Rust reader follows the newer expat, so with an older one
# the driver leaves out each document that expat refuses and that holds a character only the
# fifth edition lets into a name: whether it is well formed depends on the expat.
FIFTH_START = merged(
    [
        (0x3A, 0x3A),
        (0x41, 0x5A),
        (0x5F, 0x5F),
        (0x61, 0x7A),
        (0xC0, 0xD6),
        (0xD8, 0xF6),
        (0xF8, 0x2FF),
        (0x370, 0x37D),
        (0x37F, 0x1FFF),
        (0x200C, 0x200D),
        (0x2070, 0x218F),
        (0x2C00, 0x2FEF),
        (0x3001, 0xD7FF),
        (0xF900, 0xFDCF),
        (0xFDF0, 0xFFFD),
        (0x10000, 0xEFFFF),
    ]
)
FIFTH_CHAR = merged(
    [tuple(r) for r in FIFTH_START]
    + [(0x2D, 0x2E), (0x30, 0x39), (0xB7, 0xB7), (0x300, 0x36F), (0x203F, 0x2040)]
)


def accepted(doc: str) -> bool:
    parser = ET.XMLParser()
    try:
        parser.feed(doc.encode())
        parser.close()
    except ET.ParseError:
        return False
    return True


def ranges(pred) -> list[list[int]]:
    """The characters outside the surrogates, ``:`` aside, that ``pred`` takes."""
    out: list[list[int]] = []
    for cp in range(sys.maxunicode + 1):
        if 0xD800 <= cp < 0xE000 or cp == 0x3A or not pred(chr(cp)):
            continue
        if out and out[-1][1] == cp - 1:
            out[-1][1] = cp
        else:
            out.append([cp, cp])
    return out


def within(rs: list[list[int]], cp: int) -> bool:
    i = bisect.bisect_right(rs, [cp, sys.maxunicode + 1]) - 1
    return i >= 0 and rs[i][0] <= cp <= rs[i][1]


NAME_START = ranges(lambda c: accepted(f"<{c}a/>"))
NAME_CHAR = ranges(lambda c: accepted(f'<x a{c}b="1"/>'))
FIFTH_EDITION = NAME_START == FIFTH_START and NAME_CHAR == FIFTH_CHAR


def newer_name(cp: int) -> bool:
    """Whether the fifth edition lets ``cp`` into a name where this expat does not."""
    return (within(FIFTH_START, cp) and not within(NAME_START, cp)) or (
        within(FIFTH_CHAR, cp) and not within(NAME_CHAR, cp)
    )


def depends_on_expat(checked: bytes, answer: dict) -> bool:
    """Whether an older expat refuses ``checked`` perhaps only because its table is older: it
    takes the document once each such character is \u4e01 (a name character in every table,
    which the documents never hold otherwise)."""
    if FIFTH_EDITION or "err" not in answer:
        return False
    text = checked.decode("utf-8")
    if not any(newer_name(ord(c)) for c in text):
        return False
    swapped = "".join("\u4e01" if newer_name(ord(c)) else c for c in text)
    return "tree" in et_tree(swapped.encode())


def et_tree(checked: bytes) -> dict:
    """ElementTree's tree of ``checked``, or a refusal."""
    if bad_version(checked):
        return {"err": True}
    parser = ET.XMLParser()
    try:
        parser.feed(checked)
        return {"tree": tree(parser.close())}
    except ET.ParseError:
        return {"err": True}


# ---------------------------------------------------------------------------
# Characters

# Text characters: ASCII, controls XML allows, format and separator characters (the
# reference drops them), letters with special case or width, combining marks, digits of
# other scripts and digits int() refuses, Hangul, and characters outside the BMP.
TEXT_CHARS = list("abcXYZ019 _-.:/[]()'\"=<>&;#?!{}*") + [
    "\t",
    "\n",
    "\r",
    "\x85",
    "\xa0",
    "\xad",
    "\u200b",
    "\u200e",
    "\u202e",
    "\u2028",
    "\u2029",
    "\ufeff",
    "\u0301",
    "\u0663",
    "\u0966",
    "\uff11",
    "\xb2",
    "\u2460",
    "\xe9",
    "\u0130",
    "\u03a3",
    "\ud55c",
    "\u4e2d",
    "\U0001d7d8",
    "\U0001f600",
    "\U00010000",
    "\u3000",
    "\x7f",
    "\x1b",
    "\ufffd",
]
NAME_STARTS = list("abcxyzT_") + ["\xe9", "\u4e2d", "\ud55c", "\u0391"]
NAME_CHARS = NAME_STARTS + list("019.-") + ["\xb7", "\u0301", "\u0663"]


def assigned(c: str) -> bool:
    return unicodedata.category(c) != "Cn"


assert all(assigned(c) for c in TEXT_CHARS)


def text(n: int = 8) -> str:
    return "".join(rng.choice(TEXT_CHARS) for _ in range(rng.randrange(0, n)))


def ncname() -> str:
    return rng.choice(NAME_STARTS) + "".join(rng.choice(NAME_CHARS) for _ in range(rng.randrange(0, 3)))


def escape(s: str, in_attr: bool, quote: str = '"') -> str:
    out = []
    for c in s:
        r = rng.random()
        if c == "&" or c == "<" or (in_attr and c == quote) or c == "\r":
            out.append(rng.choice([f"&#{ord(c)};", f"&#x{ord(c):x};", f"&#x{ord(c):X};"]))
        elif c in "\t\n" and in_attr and r < 0.5:
            out.append(f"&#{ord(c)};")
        elif c not in "\t\n\r" and not (0x20 <= ord(c) <= 0xD7FF or 0xE000 <= ord(c) <= 0x10FFFF):
            out.append("?")
        elif c in "\x85\u2028\u2029\ufffe\uffff":
            out.append(c)
        elif r < 0.05:
            out.append(f"&#{ord(c)};")
        elif r < 0.08 and c in "<>&'\"":
            out.append({"<": "&lt;", ">": "&gt;", "&": "&amp;", "'": "&apos;", '"': "&quot;"}[c])
        else:
            out.append(c)
    s2 = "".join(out)
    return s2.replace("]]>", "]]&gt;")


# ---------------------------------------------------------------------------
# Raw XML documents

PREFIXES = ["p", "q", "xml", "xmlns", "ns0"]
URIS = ["u", "v", "urn:x", "a{b", "orch", " u "]
BAD_URIS = ["", "a}b", "http://www.w3.org/XML/1998/namespace", "http://www.w3.org/2000/xmlns/"]


def qname(element: bool) -> str:
    r = rng.random()
    if r < 0.08:
        return rng.choice(PREFIXES) + ":" + ncname()
    if r < 0.09:
        return rng.choice(["xmlns", "a:b:c", ":a", "a:", "1a", "a b"])
    return ncname() if not element or rng.random() < 0.5 else rng.choice(["a", "b", "testcase", "c"])


def ws() -> str:
    return "".join(rng.choice(" \t\n\r") for _ in range(rng.randrange(0, 3)))


def attrs() -> str:
    out = ""
    for _ in range(rng.randrange(0, 4)):
        r = rng.random()
        if r < 0.15:
            name = "xmlns" if rng.random() < 0.3 else "xmlns:" + rng.choice(PREFIXES)
            value = rng.choice(URIS) if rng.random() < 0.8 else rng.choice(BAD_URIS)
        else:
            name, value = qname(False), text(6)
        quote = rng.choice("\"'")
        out += " " + ws() + name + ws() + "=" + ws() + quote + escape(value, True, quote) + quote
    return out + ws()


def misc() -> str:
    r = rng.random()
    if r < 0.4:
        return ws()
    if r < 0.7:
        return "<!--" + text(5).replace("-", "") + "-->"
    return (
        "<?"
        + rng.choice(["pi", "t", "xml-stylesheet", "xmlx"])
        + rng.choice(["", " " + text(4).replace("?", "")])
        + "?>"
    )


def content(depth: int) -> str:
    out = ""
    for _ in range(rng.randrange(0, 5)):
        r = rng.random()
        if r < 0.35:
            out += escape(text(), False)
        elif r < 0.45:
            out += "<![CDATA[" + text().replace("]]>", "") + "]]>"
        elif r < 0.55:
            out += misc()
        elif depth < 4:
            out += element(depth + 1)
    return out


def element(depth: int = 0) -> str:
    name = qname(True)
    if rng.random() < 0.3:
        return "<" + name + attrs() + "/>"
    return "<" + name + attrs() + ">" + content(depth) + "</" + name + ws() + ">"


DECLS = [
    "",
    '<?xml version="1.0"?>',
    "<?xml version='1.0' encoding='UTF-8'?>",
    '<?xml version="1.0" encoding="utf-8" standalone="yes" ?>',
    '<?xml version="1.0" encoding="ascii"?>',
    '<?xml version="1.0" encoding="utf8"?>',
    '<?xml version="1.1"?>',
    '<?xml version="abc"?>',
    '<?xml version = "1.0" ?>',
    '<?xml  version="1.0"\n?>',
    "<?xml version='1.0' standalone='no'?>",
]
BAD_DECLS = [
    '<?xml version="1.0" standalone="maybe"?>',
    '<?xml encoding="utf-8"?>',
    "<?xml?>",
    '<?xml version="1.0"encoding="utf-8"?>',
    '<?XML version="1.0"?>',
    '<?xml version="1 0"?>',
    '<?xml version="1.0" encoding=""?>',
    ' <?xml version="1.0"?>',
    '<?xml version="1.0" encoding="utf-8"standalone="no"?>',
    "<?xml version='1.0' standalone='yes' encoding='utf-8'?>",
    '<?xml version="1.0" encoding="1abc"?>',
]

NASTY = [
    "<",
    ">",
    "&",
    "&amp;",
    "&nbsp;",
    "&#0;",
    "&#x110000;",
    "&#X41;",
    "]]>",
    "--",
    "<!--",
    "-->",
    "<?xml?>",
    "<?XmL x?>",
    "<!x>",
    "<![CDATA[",
    "\x01",
    "\ufffe",
    "\x00",
    "'",
    '"',
    "=",
    ":",
    "</a>",
    "<a>",
    "<b/>",
    " ",
    "\r",
    "\r\n",
    "<!DOCTYPE",
    "\u200b",
    "xmlns:p=''",
    "?>",
    "/",
]


def mutate(doc: str) -> str:
    for _ in range(rng.randrange(1, 3)):
        i = rng.randrange(0, len(doc) + 1)
        r = rng.random()
        if r < 0.5:
            doc = doc[:i] + rng.choice(NASTY) + doc[i:]
        elif r < 0.8:
            doc = doc[:i] + doc[i + rng.randrange(1, 4) :]
        else:
            k = rng.randrange(0, len(doc) + 1)
            doc = doc[:i] + doc[min(i, k) : max(i, k)] + doc[i:]
    return doc


def document() -> bytes:
    decl = rng.choice(DECLS) if rng.random() < 0.85 else rng.choice(BAD_DECLS)
    doc = decl + misc() + element() + misc()
    if rng.random() < 0.4:
        doc = mutate(doc)
    data = doc.encode()
    if rng.random() < 0.05:
        data = b"\xef\xbb\xbf" + data
    return data


def tree(root: ET.Element) -> list:
    out = []
    for el in root.iter():
        out.append([el.tag, [list(kv) for kv in el.attrib.items()], el.text or "", len(el)])
    return out


# Short documents from a vocabulary of tokens, to reach the corners of the grammar.
TOKENS = [
    "<a",
    "<b",
    "<p:a",
    "<xml:a",
    "<a:b:c",
    ">",
    "/>",
    "</a>",
    "</b>",
    "</p:a>",
    "</a >",
    " ",
    "\t",
    "\n",
    "\r",
    "\r\n",
    "b='1'",
    'b="2"',
    "c=''",
    "b",
    "=",
    "'",
    '"',
    "xmlns='u'",
    "xmlns=''",
    "xmlns:p='u'",
    "xmlns:p=''",
    "xmlns:xml='u'",
    "p:b='1'",
    "q:b='1'",
    "xml:lang='k'",
    "&amp;",
    "&lt;",
    "&#9;",
    "&#13;",
    "&#x41;",
    "&#0;",
    "&x;",
    "&",
    ";",
    "<!--",
    "-->",
    "--",
    "-",
    "<?pi",
    "<?xml",
    "?>",
    "<![CDATA[",
    "]]>",
    "]",
    "x",
    "\xe9",
    "\u200b",
    "\ufffe",
    "\U00010000",
    "<?xml version='1.0'?>",
    "<?xml version='1.0' encoding='ascii'?>",
    "<!x>",
    ":",
    "1",
    "\xb7",
]


def token_document() -> bytes:
    doc = "".join(rng.choice(TOKENS) for _ in range(rng.randrange(1, 14)))
    if rng.random() < 0.5:
        doc = "<a>" + doc + "</a>"
    return doc.encode()


# Documents written by hand for expat's corners (each checked against ElementTree below).
FIXED = [
    '<?xml version="abc"?><a/>',
    '<?xml version="1"?><a/>',
    "<?xml version='1.0'?><a/>",
    '<?xml version="1.0" standalone="no"?><a/>',
    '<?xml version="1.0" standalone="yes" encoding="utf-8"?><a/>',
    '<?xml version="1.0" foo="x"?><a/>',
    '<?xml version="1.0"?>',
    '<?xml version="1.0" encoding="us-ascii"?><a><!--\xe9--></a>',
    '<?xml version="1.0" encoding="UTF8"?><a>\xe9</a>',
    '<?xml version="1.0" encoding="Utf-8"?><a b="\xe9"/>',
    '<?xml\tversion="1.0"?><a/>',
    '<?xml version=""?><a/>',
    '<?xml version="1.0" encoding="utf_8"?><a/>',
    '<?xml version="1.0" standalone="YES"?><a/>',
    '<!--x--><?xml version="1.0"?><a/>',
    '<a b="1"c="2"/>',
    "<a b =\"1\" c= '2'/>",
    "<:a/>",
    "<a:/>",
    "<a:1/>",
    "<a: b/>",
    '<a b:="1"/>',
    '<a :b="1"/>',
    '<a xmlns:a="u"><a:b:c/></a>',
    '<a xmlns:a="u" a:b:c="1"/>',
    '<a xmlns:a="u"><a:\xb7b/></a>',
    '<a xmlns:a="u"><a:b\xb7/></a>',
    "<a>&#X41;</a>",
    "<a>&#0065;</a>",
    "<a>&#x00000041;</a>",
    "<a>&#99999999999;</a>",
    "<a>&#x110000;</a>",
    "<a>&#;</a>",
    "<a>&#x;</a>",
    "<a>&#xd800;</a>",
    "<a>&#0;</a>",
    "<a>&#9;&#10;&#13;&#32;</a>",
    "<a>&amp;&lt;&gt;&apos;&quot;</a>",
    "<a>&AMP;</a>",
    "<a>& amp;</a>",
    "<a>&amp</a>",
    "<a>&a:b;</a>",
    "<?a:b x?><a/>",
    "<?xm x?><a/>",
    "<?XmL x?><a/>",
    "<?a?><a/>",
    "<?a\x01?><a/>",
    "<?a b??><a/>",
    "<?a b?c?><a/>",
    "<?pi?x?><a/>",
    "<?pi ?><a/>",
    "<a><!-- a - b --></a>",
    "<a><!-- a ---></a>",
    "<a><!---></a>",
    "<a><!----></a>",
    "<a><!--x--y--></a>",
    "<a><!--x--->y</a>",
    "<a>x<!--a--b-->y</a>",
    "<a><!-- \x01 --></a>",
    "<a><![CDATA[x]]y]]></a>",
    "<a><![CDATA[\x01]]></a>",
    "<![CDATA[x]]><a/>",
    "<a/><![CDATA[x]]>",
    "<a/><!--x--><?p?> ",
    "<a><!ELEMENT x></a>",
    "<a>></a>",
    "<a>]]</a>",
    "<a>]></a>",
    '<a b=">"/>',
    "<a b='\"'/>",
    '<a b="&#60;"/>',
    "<a\u200b/>",
    "<\U00010000/>",
    "<a\U00010000/>",
    "<a>\U00010000</a>",
    # Only the fifth edition lets U+203F follow a name's first character; with an older expat
    # the driver leaves these out. The last one would repeat an attribute if the character
    # were swapped for an ASCII letter.
    "<a\u203f/>",
    "<\u203f/>",
    '<x a\U00010000="1" aa="2"/>',
    "<a>\ufffd</a>",
    "<a>\uffff</a>",
    "<a/>\xa0",
    '<a xmlns:p="u" xmlns:q="u" p:x="1" q:x="2"/>',
    '<a xmlns:xmlns="u"/>',
    '<a xmlns:xml="v"/>',
    '<a xmlns:xml="http://www.w3.org/XML/1998/namespace"/>',
    '<a xmlns:p="http://www.w3.org/2000/xmlns/"/>',
    '<a xmlns:p="u"><p:b xmlns:p="v"/></a>',
    '<p:a xmlns:p="u"></a>',
    '<a xmlns="&amp;x"/>',
    '<a xmlns:p="u{v}"/>',
    '<a xmlns:p="&#125;"/>',
    '<a xmlns="u{v"/>',
    '<a xmlns:p=" u "><p:b/></a>',
    '<a xml:lang="x" xml:lang="y"/>',
    "<xml:a/>",
    "<xmlx:a/>",
    '<a xmlx:b="1"/>',
    '<a xmlns:Xml="u"/>',
    '<a xmlns:p="u"><b p:x="1" xmlns:p="w"/></a>',
    "<xmlns/>",
    '<a xmlns="u"><b xmlns=""/></a>',
    '<a xmlns:p="u"><b xmlns:p=""/></a>',
    '<a xmlns:p="u"><b/><p:c/></a>',
    '<a xmlns:p="u"><b xmlns:p="v"/><p:c/></a>',
    "<a><b></a></b>",
    "<a",
    "<a/",
    '<a b="1',
    "<a></a",
    "<a>&#1",
    "<a></a\n>",
    "<a>x\r</a>",
    "<a><b/>x<!--c-->y</a>",
    "<a>x<?p q?>y<![CDATA[z]]>w<b>v</b>u</a>",
    "<a>\x85\u2028</a>",
    '<a b="&#xD;"/>',
    "<a>&#xD;</a>",
    '<a b="x\r\ny"/>',
    '<a b="&#9;\t"/>',
    "<a\r\nb='1'\r/>",
]

xml_cases = []
for doc in FIXED:
    data = doc.encode()
    try:
        checked = j._check_bytes(data, j.MAX_JUNIT_BYTES)
    except j.JUnitError:
        continue
    answer = et_tree(checked)
    if not depends_on_expat(checked, answer):
        xml_cases.append([checked.hex(), answer])
while len(xml_cases) < 8000 + len(FIXED):
    data = document() if len(xml_cases) < 4000 + len(FIXED) else token_document()
    try:
        checked = j._check_bytes(data, j.MAX_JUNIT_BYTES)
    except j.JUnitError:
        continue
    answer = et_tree(checked)
    if not depends_on_expat(checked, answer):
        xml_cases.append([checked.hex(), answer])

# ---------------------------------------------------------------------------
# JUnit files

SUITE_NAMES = ["pytest", "pytest tests", "jest tests", "vitest tests", "nextest-run", "x", "", "Pytest"]
RUNNERS = [
    None,
    None,
    "pytest",
    "jest",
    " Vitest ",
    "go",
    "gotestsum",
    "cargo",
    "nextest",
    "cargo-nextest",
    "unittest",
]
FILES = ["tests/test_a.py", "tests/sub/test_b.py", "test_c.txt", "pkg/test_d.py", ""]
CLASSNAMES = [
    "tests.test_a",
    "tests.test_a.TestK",
    "tests.test_a.TestK.Inner",
    "tests.sub.test_b",
    "test_c.txt",
    "pkg.test_d.\u00c9Class",
    "pkg.test_d.\u00e9class",
    "src/a.test.ts",
    "github.com/x/y",
    "",
]
MESSAGES = [
    "collection failure",
    "[XPASS(strict)] x",
    "boom\n  at x",
    "No module named 'foo.bar'",
    "cannot import name 'n' from 'm.x'",
    "E   ModuleNotFoundError: No module named 'a.'",
    "",
]
TOTALS = [
    "0",
    "1",
    "2",
    " 1 ",
    "\u0661",
    "\xb2",
    "x",
    "-1",
    "\u0663\u0660",
    "1\u3000",
    "",
    "99999999999999999999",
]


def attr(name: str, value: str) -> str:
    return f' {name}="{escape(value, True)}"'


def testcase(fmt_hint: str) -> str:
    out = "<testcase"
    if rng.random() < 0.9:
        out += attr("classname", rng.choice(CLASSNAMES) if rng.random() < 0.8 else text(10))
    if rng.random() < 0.95:
        out += attr("name", rng.choice(["test_ok", "test_x[a - b]", "TestMain", "src/a.test.ts", text(8)]))
    if fmt_hint == "pytest" and rng.random() < 0.7:
        out += attr("file", rng.choice(FILES))
    out += ">"
    for _ in range(rng.randrange(0, 3)):
        tag = rng.choice(
            ["failure", "error", "skipped", "flakyFailure", "rerunError", "system-out", "property"]
        )
        el = "<" + tag
        if rng.random() < 0.6:
            el += attr("message", rng.choice(MESSAGES) if rng.random() < 0.6 else text(20))
        if tag == "skipped" and rng.random() < 0.4:
            el += attr("type", rng.choice(["pytest.xfail", "pytest.skip", "x"]))
        if rng.random() < 0.5:
            el += ">" + escape(rng.choice(MESSAGES) + text(30), False) + "</" + tag + ">"
        else:
            el += "/>"
        out += el
    return out + "</testcase>"


def suite(depth: int = 0) -> str:
    hint = rng.choice(["pytest", "other"])
    out = "<testsuite" + attr("name", rng.choice(SUITE_NAMES))
    for t in ("failures", "errors", "skipped"):
        if rng.random() < 0.4:
            out += attr(t, rng.choice(TOTALS))
    out += ">"
    if rng.random() < 0.1:
        out += '<properties><property name="go.version" value="go1.22"/></properties>'
    for _ in range(rng.randrange(0, 6)):
        out += testcase(hint)
    if depth < 1 and rng.random() < 0.15:
        out += suite(depth + 1)
    return out + "</testsuite>"


def fix_totals(doc: str) -> str:
    """Rewrite totals so most pytest files pass the totals check."""
    root = ET.fromstring(doc)
    for s in root.iter("testsuite"):
        for attr_name, tag in (("failures", "failure"), ("errors", "error"), ("skipped", "skipped")):
            if s.get(attr_name) is not None:
                s.set(attr_name, str(sum(1 for _ in s.iter(tag))))
    return ET.tostring(root, encoding="unicode")


def junit_doc() -> bytes:
    if rng.random() < 0.2:
        doc = suite()
    else:
        doc = "<testsuites" + attr("name", rng.choice(SUITE_NAMES)) + ">"
        doc += "".join(suite() for _ in range(rng.randrange(0, 3))) + "</testsuites>"
    if rng.random() < 0.5:
        try:
            doc = fix_totals(doc)
        except ET.ParseError:
            pass
    r = rng.random()
    if r < 0.05:
        doc = '<x xmlns="u">' + doc + "</x>"
    elif r < 0.08:
        doc = doc.replace("<testsuite", '<testsuite xmlns="u"', 1)
    elif r < 0.12:
        doc = mutate(doc)
    elif r < 0.14:
        doc = "<!DOCTYPE x>" + doc
    elif r < 0.16:
        doc = '<?xml version="1.0" encoding="latin-1"?>' + doc
    data = doc.encode()
    if rng.random() < 0.02:
        data = b"\xff\xfe" + data
    if rng.random() < 0.02:
        data += b"\xc3"
    return data


def report_json(rep: j.JUnitReport) -> dict:
    return {
        "format": rep.format,
        "cases": [[c.id, str(c.status), c.xfail, c.xpass_strict, c.retried, c.message] for c in rep.cases],
        "collection_errors": list(rep.collection_errors),
        "collection_missing": [list(t) for t in rep.collection_missing],
        "counts": rep.counts(),
    }


ERROR_KINDS = [
    ("\ub108\ubb34 \ud07c", "too_large"),
    ("UTF-8\uc774 \uc544\ub2d8", "not_utf8"),
    ("DTD", "dtd"),
    ("XML\uc744 \uc77d\uc9c0 \ubabb\ud568", "xml"),
    ("\ucd5c\uc0c1\uc704 \uc694\uc18c\uac00 \uc544\ub2d8", "not_root"),
    ("\ud569\uacc4\uc640", "totals"),
]


def run_junit(data: bytes, runner: str | None, max_bytes: int) -> dict:
    try:
        if bad_version(j._check_bytes(data, max_bytes)):
            return {"err": "xml", "detail": None}
    except j.JUnitError:
        pass
    try:
        return {"ok": report_json(j.parse_junit(data, runner=runner, max_bytes=max_bytes))}
    except j.JUnitError as e:
        kind = next(k for needle, k in ERROR_KINDS if needle in str(e))
        detail = str(e).rsplit("(", 1)[-1].rstrip(")") if kind == "not_root" else None
        return {"err": kind, "detail": detail}
    except ValueError:
        return {"err": "unreadable_total", "detail": None}


junit_cases = []
for _ in range(3000):
    data = junit_doc()
    runner = rng.choice(RUNNERS)
    max_bytes = j.MAX_JUNIT_BYTES if rng.random() < 0.97 else rng.randrange(0, 400)
    junit_cases.append([data.hex(), runner, max_bytes, run_junit(data, runner, max_bytes)])

# ---------------------------------------------------------------------------
# Runner output

OUT_LINES = [
    "=== short test summary info ===",
    "== short test summary info ==",
    "short test summary info",
    "FAILED {id} - boom",
    "ERROR {id}",
    "FAILED {id}",
    "XPASS {id}",
    "PASSED {id}",
    "FAILED[1] {id} - x",
    "FAILED (a) {id}",
    "failed {id}",
    "\x1b[31mFAILED\x1b[0m {id} - x",
    "  FAILED {id}",
    "FAILED {id}  ",
    "=== 1 failed in 0.1s ===",
    "",
    "random line",
    "ERROR {id} - a - b",
]

output_cases = []
for _ in range(1500):
    data = junit_doc()
    runner = "pytest" if rng.random() < 0.5 else None
    try:
        rep = j.parse_junit(data, runner=runner)
    except ValueError:
        continue
    if bad_version(j._check_bytes(data, j.MAX_JUNIT_BYTES)):
        continue
    ids = [c.id for c in rep.cases] or ["x"]
    ids += ["t.py::a - b", "nope"]
    lines = [OUT_LINES[0]] if rng.random() < 0.5 else []
    for _ in range(rng.randrange(0, 8)):
        tid = rng.choice(ids)
        if rng.random() < 0.2:
            tid += " - " + text(4)
        lines.append(rng.choice(OUT_LINES).replace("{id}", tid))
    sep = rng.choice(["\n", "\r\n", "\r", "\x1c", "\u2028"])
    output = sep.join(lines)
    problem = j.pytest_output_problem(rep, output)
    found = None
    if problem is not None:
        head = "pytest \ucd9c\ub825\uc5d0\uc11c "
        found = [
            problem[len(head) : problem.index("\uc778 \ud14c\uc2a4\ud2b8")],
            problem.split("\uc785\ub2c8\ub2e4: ", 1)[1],
        ]
    output_cases.append([data.hex(), runner, output, found])

DESELECT = [
    "2 deselected",
    "collected 9 items / 12 deselected",
    "x2 deselected",
    "2 deselectedx",
    "3 deselected,",
    "\u0663\u0661 deselected",
    "\xb2 deselected",
    "\u0301" + "4 deselected",
    "\u00e95 deselected",
    "5 deselected\u0301",
    "99999999999999999999999 deselected",
    "_6 deselected",
    "7  deselected",
    "(8 deselected)",
    "\U0001d7d8\U0001d7e3 deselected",
    "\uff19 deselected",
    "1 deselected 2 deselected",
]
deselected_cases = []
for _ in range(1500):
    out = "".join(rng.choice(DESELECT + [text(4)]) for _ in range(rng.randrange(0, 5)))
    deselected_cases.append([out, min(j.pytest_deselected(out), 2**64 - 1)])

IMPORTS = [
    "No module named 'a'",
    "No module named 'a.b.'",
    "No module named '1a'",
    "No module named ''",
    "cannot import name 'n' from 'm'",
    "cannot import name '' from 'm'",
    "cannot import name 'x\ny' from 'm'",
    "cannot import name 'n' from 'm.'",
    "No module named 'a" + "b" * 205 + "'",
    "No module named '\u00e9'",
    'No module named "a"',
    "cannot import name 'it's' from 'm'",
]
import_cases = []
for _ in range(1500):
    t = "".join(rng.choice(IMPORTS + [text(3), "\n"]) for _ in range(rng.randrange(0, 5)))
    found = j.import_error(t)
    import_cases.append([t, list(found) if found else None])

runner_cases = [
    [r, j.format_for_runner(r)]
    for r in [
        "pytest",
        " PyTest ",
        "go",
        "GO\t",
        "cargo-nextest",
        "nextest ",
        "unittest",
        "",
        "\u3000jest",
        "Jest\x1c",
    ]
]

# ---------------------------------------------------------------------------
# Tables

digit_not_decimal = [cp for cp in range(sys.maxunicode + 1) if chr(cp).isdigit() and not chr(cp).isdecimal()]

json.dump(
    {
        "python": sys.version.split()[0],
        "expat": pyexpat.EXPAT_VERSION,
        "unicode": unicodedata.unidata_version,
        "name_start": NAME_START,
        "name_char": NAME_CHAR,
        "fifth_edition": FIFTH_EDITION,
        "plane_1_names": accepted("<\U00010000/>"),
        "fifth_start": FIFTH_START,
        "fifth_char": FIFTH_CHAR,
        "digit_not_decimal": digit_not_decimal,
        "xml": xml_cases,
        "junit": junit_cases,
        "output": output_cases,
        "deselected": deselected_cases,
        "import_error": import_cases,
        "runner": runner_cases,
    },
    sys.stdout,
)
