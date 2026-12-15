kind: additive

`DisplayText` strips terminal control characters on every path, and `TargetRef`, `ActionSpec` and
`ActionRequest` refuse to encode what they refuse to decode (`c/contract-text-invariants`,
DESIGN.md §27.1, §27.2 rule (1), §31 I4). The fields stay public (docs/RUST_ARCHITECTURE.md §6);
whether to make them private is decided after the open stacks have landed.

- New `text::strip_terminal_controls(&str) -> Cow<str>` and `text::is_terminal_safe(&str) -> bool`,
  without a new dependency, character by character (never inside a UTF-8 sequence). Removed: a
  complete escape sequence as a whole (CSI `ESC [` or U+009B up to its final byte; OSC, DCS, SOS,
  PM and APC, 7-bit or 8-bit, up to BEL or ST over printable text; the other `ESC` sequences such
  as `ESC ( B` and `ESC c`), only the introducer of an unfinished one, every other control
  character but `\n` (C0, DEL, C1) and every format character (Unicode 16 `General_Category=Cf`:
  bidi controls, zero-width and tag characters, the soft hyphen, ..., plus the unassigned rest of
  U+2060..U+206F and U+E0000..U+E007F). `\r\n`, a lone `\r`, U+2028 and U+2029 become `\n`, and a
  tab a space, as the reference does (`session.clean_text` turns `\r` into `\n` before
  `session._strip_controls` maps the rest). The predicate holds exactly for the texts the function
  leaves unchanged. Terminal safety only: secret masking, NFKC and the `‹›` swap stay in the
  engine's `clean_text`, which still runs before text becomes a `DisplayText`.
- Since every `Cf` character goes, ZWJ and ZWNJ (U+200D, U+200C) go too, as in DESIGN I4 and the
  reference `clean_text`: an emoji ZWJ sequence (woman, ZWJ, laptop) shows as its parts, and a
  script that needs ZWNJ may change shape. The card text check on the open engine branches
  (`cards.rs` `text_problem`, P1a) allows both, so such a title is stored as written and drawn
  without them.
- `DisplayText::new`, decoding and encoding apply it, and none of them refuses a text (owner
  decision: strip, never reject; refusing on decode would turn one unclean log line into a
  protocol error that disconnects the screens). Encoding also writes `tainted: true` for model,
  worker and external text whatever the field holds. `DisplayText` gets a hand-written
  `Serialize`; the keys and their order are unchanged.
- Against the reference regex (`session._ANSI_RE`): 8-bit sequences, DCS, SOS, PM and APC
  payloads and `ESC (`-style sequences go whole instead of leaving text behind, and an
  unterminated OSC keeps its text (the reference drops it up to the next ESC or the end).
  Against the reference character filter (`session._strip_controls`, which drops the categories
  `Cc`, `Cf`, `Cs`, `Co` and `Cn`): private-use (`Co`) and unassigned (`Cn`) characters stay,
  apart from the unassigned ones in the two `Cf` blocks above, because they cannot drive a
  terminal; `Cs` cannot occur in a Rust `str`. The blocked set is exactly the Unicode 16.0 `Cc`,
  `Cf`, `Zl` and `Zp` code points but `\n` (236) plus those 32 unassigned ones.
- `TargetRef`, `ActionSpec` and `ActionRequest` get hand-written `Serialize` impls that refuse an
  id `TargetRef::new` refuses, an `ActionSpec` without exactly one of `action`, `query` and `copy`,
  and `params` of another action, with the decoder's messages. A valid value encodes as before.
- New API, nothing removed or renamed: `ActionRequest::new(request_id, params, item_id, target,
  expect)` takes `action` from `params`; read accessors `DisplayText::{text, origin, tainted,
  truncated}` (`tainted()` is true for model, worker and external text), `TargetRef::{kind, id}`,
  `ActionRequest::action` and `ActionSpec::{action, query, copy}`.
- Mock: none of the 1959 display texts in the 73 scenarios holds a character this strips; a new
  orch-mock test fails if one ever does, since decoding would otherwise change it silently.

Additive: no type, field, key or value is added, removed or renamed, and no JSON that decoded
before is refused. What changes is the handling of values that break rules DESIGN already states
(§27.2: the text is cleaned and model, worker and external text is tainted; §27.2, §27.4 and §27.5:
the rules the decoders already enforce), and no writer emits such a value: the Mock scenarios hold
none, and the in-flight negative tests refuse a bad request before encoding it. This is the
second reason of `20261211-contract-strict.md`; its first one (the contract was still being fixed
in 0-B) no longer applies, so the kind rests on this one alone. `status_schema.json` does not
change.
