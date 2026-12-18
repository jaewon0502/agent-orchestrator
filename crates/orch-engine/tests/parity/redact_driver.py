"""Python side of the redact parity test (crates/orch-engine/tests/redact_parity.rs).

Runs the frozen reference ``src/orch/redact.py`` on seeded random texts and JSON values and
prints, as JSON, each case with the reference's answer. Token-shaped strings are made at
run time, so this file holds no secret-shaped literal.

The texts are built from the patterns' own pieces (prefixes, field names, separators, PEM
lines) and runs of characters whose lengths sit on the patterns' bounds, with Python's
case-insensitive look-alikes (long s, Kelvin sign, dotted and dotless i), Unicode white
space and digits mixed in.

It also prints the characters Python's ``\\s`` and ``\\d`` match, and checks that the only
non-ASCII characters ``(?i)[a-z]`` matches are the four the port spells out.

Usage: python3 -I redact_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import re
import string
import sys
import unicodedata

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import redact  # noqa: E402

RNG = random.Random(20261212)
B62 = string.ascii_letters + string.digits
B64URL = B62 + "-_"
VALUE = B62 + "-._~+/"
UPPER_DIGITS = string.ascii_uppercase + string.digits
LOOKALIKE = {"s": "\u017f", "k": "\u212a", "i": "\u0130", "I": "\u0131"}
BOUNDS = (1, 2, 12, 15, 16, 19, 20, 21, 29, 30, 34, 35, 36, 39, 40, 41, 59, 64, 65, 120, 251, 252)

PREFIXES = (
    "sk-ant-oat01-",
    "sk-ant-ort99-",
    "sk-ant-api03-",
    "sk-ant-admin01-",
    "sk-ant-\u0663\u0664-",
    "sk-ant-oat\u0661\u0662-",
    "sk-ant-",
    "sk-proj-",
    "sk-svcacct-",
    "sk-admin-",
    "sk-",
    "T3Blbk" + "FJ",
    "hf_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github" + "_pat_",
    "AKIA",
    "ASIA",
    "AIza",
    "ya29.",
    "1//0",
)
FIELDS = (
    "aws_secret_access_key",
    "AWS_SECRET_ACCESS_KEY",
    "authorization",
    "Authorization",
    "proxy-authorization",
    "Proxy-Authorization",
    "x-api-key",
    "X-Goog-Api-Key",
    "api_key",
    "api-key",
    "apikey",
    "ApiKey",
    "access_token",
    "accessToken",
    "refresh-token",
    "id_token",
    "client_secret",
    "clientSecret",
    "password",
    "PASSWORD",
)
SCHEMES = ("Bearer ", "bearer\t", "BASIC ", "token ", "Bearer\u00a0", "bearer\x1c", "Token\n")
SEPARATORS = ("=", ": ", ":", " = ", '"', "'", '": "', "='", "\t=\t", "\x1d:\x1e", "\u2003=")
NOISE = (
    " ",
    "\n",
    "\\n",
    "\\r",
    "x",
    "_",
    "-",
    ".",
    "/",
    "+",
    "~",
    "==",
    "=",
    "\u00e9",
    "\ud55c",
    "\U0001f600",
    "\u0660\u0661",
    "\u0085",
    "settings.ANTHROPIC_API_KEY",
    "YOUR_ACCESS_TOKEN",
    "oauth2AccessTokenProvider",
)
PEM_TYPES = ("", "RSA ", "EC ", "OPENSSH ", "ENCRYPTED ", "rsa ")


def run(alphabet: str, n: int | None = None) -> str:
    if n is None:
        n = RNG.choice(BOUNDS)
    return "".join(RNG.choice(alphabet) for _ in range(n))


def lookalike(word: str) -> str:
    """Swap some letters for their case-insensitive look-alikes or other case."""
    out = []
    for ch in word:
        r = RNG.random()
        if ch.lower() in LOOKALIKE and r < 0.25:
            out.append(LOOKALIKE[ch.lower()] if ch != "i" or RNG.random() < 0.5 else LOOKALIKE["I"])
        elif r < 0.4:
            out.append(ch.swapcase())
        else:
            out.append(ch)
    return "".join(out)


def pem(lines: int, end: bool, sep: str) -> str:
    kind = RNG.choice(PEM_TYPES)
    body = sep.join(run(B62 + "+/=", RNG.choice((8, 16, 40, 64))) for _ in range(lines))
    text = f"-----BEGIN {kind}PRIVATE KEY-----{sep}{body}"
    if end:
        text += f"{sep}-----END {RNG.choice(PEM_TYPES)}PRIVATE KEY-----"
    return text


EDGES = ("", "", " ", "_", "-", ".", "/", "+", "a", "Z", "0", "=", "\u00e9", "\u017f", "\n", "\\n")


def shaped() -> str:
    """One token of exactly a pattern's shape, its lengths on the bounds."""

    def n(*xs: int) -> int:
        return RNG.choice(xs)

    shapes = (
        lambda: "sk-" + run(B62, n(19, 20, 21)) + "T3Blbk" + "FJ" + run(B62, n(19, 20, 21)),
        lambda: "hf_" + run(B62, n(29, 30, 34, 64, 65)),
        lambda: "gh" + RNG.choice("pousrx") + "_" + run(B62, n(35, 36, 40, 251, 252)),
        lambda: "github" + "_pat_" + run(B62, n(19, 20, 22)) + "_" + run(B62, n(39, 40, 59)),
        lambda: RNG.choice(("AKIA", "ASIA", "akia")) + run(UPPER_DIGITS, n(15, 16, 17)),
        lambda: "AIza" + run(B64URL, n(34, 35, 36)),
        lambda: (
            "ya29."
            + run(B64URL, n(19, 20, 30))
            + "".join("." + run(B64URL, n(1, 5)) for _ in range(n(0, 1, 2)))
            + RNG.choice(("", ".", ".."))
        ),
        lambda: "1//0" + run(B64URL, n(29, 30, 31)),
        lambda: lookalike("aws_secret_access_key") + RNG.choice(SEPARATORS) + run(B62 + "/+", n(39, 40, 41)),
        lambda: (
            RNG.choice(("sk-ant-oat", "sk-ant-ort", "sk-ant-api", "sk-ant-admin"))
            + run(string.digits, n(1, 2, 3))
            + "-"
            + run(B64URL, n(19, 20, 21))
        ),
    )
    return RNG.choice(EDGES) + RNG.choice(shapes)() + RNG.choice(EDGES)


def piece() -> str:
    r = RNG.random()
    if r < 0.2:
        return shaped()
    r = RNG.random()
    if r < 0.35:
        p = RNG.choice(PREFIXES)
        return p + run(RNG.choice((B62, B64URL, UPPER_DIGITS, VALUE)))
    if r < 0.55:
        f = RNG.choice(FIELDS)
        if RNG.random() < 0.4:
            f = lookalike(f)
        scheme = RNG.choice(SCHEMES) if "auth" in f.lower() and RNG.random() < 0.5 else ""
        value = run(RNG.choice((VALUE, B62, string.ascii_lowercase, B62 + "\u017f\u212a")))
        return f + RNG.choice(SEPARATORS) + scheme + value + RNG.choice(("", "", "=", "==", '"'))
    if r < 0.62:
        return lookalike(RNG.choice(SCHEMES)) + run(RNG.choice((VALUE, B62)))
    if r < 0.67:
        return pem(RNG.randint(0, 4), RNG.random() < 0.5, RNG.choice(("\n", "\\n", " ", "\r\n")))
    if r < 0.85:
        return RNG.choice(NOISE)
    return run(RNG.choice((B62, B64URL, VALUE, UPPER_DIGITS)))


def text() -> str:
    return "".join(piece() for _ in range(RNG.randint(1, 7)))


def far_pem() -> list[str]:
    """PEM blocks whose END line starts just inside or just past the reach of the head."""
    out = []
    for gap in (16_383, 16_384, 16_385):
        head = "-----BEGIN RSA PRIVATE KEY-----"
        filler = "\n".join(run(B62, 63) for _ in range(gap // 64 + 1))[:gap]
        out.append("x " + head + filler + "-----END RSA PRIVATE KEY----- tail")
    return out


def failing_runs() -> list[str]:
    """Texts where a look-behind or an END search fails many times in a row: runs of token
    characters full of pattern prefixes, and many PEM heads before one far END line."""
    prefixes = (
        "sk-ant-",
        "sk-ant-oat01-",
        "sk-proj-",
        "sk-",
        "ghp_",
        "hf_",
        "ya29.",
        "AKIA",
        "xoxb-",
        "glpat-",
    )
    out = []
    for _ in range(400):
        parts = [
            RNG.choice(prefixes) if RNG.random() < 0.5 else run(RNG.choice((B62, B64URL)), RNG.randint(1, 30))
            for _ in range(RNG.randint(2, 12))
        ]
        out.append(RNG.choice(("", "x", "_", "-", " ", ".", "/")) + "".join(parts))
    out.append("x" + "sk-ant-" * 300)
    out.append("a" + ("ya29." + "A" * 20 + ".") * 100)
    out.append("-----BEGIN RSA PRIVATE KEY-----" * 50 + "x" * 100 + "-----END RSA PRIVATE KEY-----")
    heads = ("-----BEGIN PRIVATE KEY----- " + "A" * 20 + "\n") * 30
    out.append(heads + " " * 16_390 + "-----END PRIVATE KEY-----")
    return out


def finding(f: redact.Finding) -> list[object]:
    return [f.kind, f.start, f.end, f.fingerprint, f.registered]


def json_value(depth: int = 0) -> object:
    r = RNG.random()
    if depth < 3 and r < 0.25:
        keys = sorted(
            {
                RNG.choice(
                    (
                        lookalike(RNG.choice(sorted(redact.SENSITIVE_KEYS))),
                        RNG.choice(sorted(redact.SENSITIVE_KEYS)).upper(),
                        RNG.choice(("note", "msg", "Secret", "TOKEN", "x")),
                        text(),
                    )
                )
                for _ in range(RNG.randint(0, 5))
            }
        )
        return {k: json_value(depth + 1) for k in keys}
    if depth < 3 and r < 0.4:
        return [json_value(depth + 1) for _ in range(RNG.randint(0, 4))]
    if r < 0.5:
        return RNG.choice((None, True, False, 0, 7, -3, 1.5))
    if r < 0.6:
        return RNG.choice(("short", "1234567", "12345678", "[REDACTED:x]", "[REDACTED:a_b]\n", "[REDACTED:]"))
    return text()


def char_sets() -> dict[str, list[int]]:
    space = [c for c in range(0x110000) if 0xD800 > c or c > 0xDFFF if re.fullmatch(r"\s", chr(c))]
    digit = [c for c in range(0x110000) if 0xD800 > c or c > 0xDFFF if re.fullmatch(r"\d", chr(c))]
    folds = {
        c for c in range(0x80, 0x110000) if (0xD800 > c or c > 0xDFFF) and re.fullmatch(r"(?i)[a-z]", chr(c))
    }
    if folds != {0x130, 0x131, 0x17F, 0x212A}:
        sys.exit(f"Python's IGNORECASE letters changed: {sorted(hex(c) for c in folds)}")
    # Characters this Python's Unicode database does not know: a newer regex crate may class
    # them differently.
    unassigned = [
        c for c in range(0x110000) if (0xD800 > c or c > 0xDFFF) and unicodedata.category(chr(c)) == "Cn"
    ]
    return {"space": space, "digit": digit, "unassigned": unassigned}


def main() -> None:
    texts = [text() for _ in range(4000)] + far_pem()
    secrets = sorted(
        {run(B62, 12) for _ in range(3)} | {"hunter2hunter2", "hunter2hunter2xx", "pa\u017fsword9!"}
    )
    fp_only = [redact.fingerprint(run(B62, 40))]
    reg_texts = []
    for _ in range(600):
        parts = [piece() for _ in range(RNG.randint(1, 4))]
        parts.insert(RNG.randint(0, len(parts)), RNG.choice(secrets))
        reg_texts.append("".join(parts))
    known = redact.Redactor(secrets, known_fingerprints=fp_only)
    # A fingerprint registered for a token the patterns find.
    tok = "ghp_" + run(B62, 36)
    known_fp = redact.Redactor(known_fingerprints=[redact.fingerprint(tok)])
    reg_texts.append(f"a {tok} b")
    objs = [json_value() for _ in range(800)]
    try:
        redact.Redactor(["short"])
        short_refused = False
    except ValueError:
        short_refused = True
    # Drawn last so the earlier seeded cases stay as they were.
    texts += failing_runs()
    out = {
        "texts": [[t, [finding(f) for f in redact.find(t)], redact.redact(t)] for t in texts],
        "secrets": secrets,
        "fingerprints": fp_only,
        "registered": [[t, [finding(f) for f in known.find(t)], known.redact(t)] for t in reg_texts],
        "fp_token": tok,
        "fp_registered": [finding(f) for f in known_fp.find(f"a {tok} b")],
        "objects": [[o, redact.redact_obj(o)] for o in objs],
        "sensitive_keys": sorted(redact.SENSITIVE_KEYS),
        "looks_random": [[v, redact._looks_random(v)] for v in (run(VALUE) for _ in range(500))],
        "short_refused": short_refused,
        "chars": char_sets(),
    }
    json.dump(out, sys.stdout, ensure_ascii=True)


main()
