kind: additive

`Stdin::Prompt`, and a per-adapter statement of how reasoning tokens count
(`c/harness-stdin-prompt`, DESIGN.md §4.7, §16.8). Team B's Codex worker (#65) writes
`LaunchSpec::prompt` to stdin as is and closes it, while `Stdin::Pipe` means stream input in the
reference: the runner writes only `encode_user_message` lines there (`proc.py` `send_line`), and
refuses a stdin mode it does not know. A `Launch` could not say which of the two it wanted, so a
runner written to the reference would send Codex a JSON-encoded prompt and the run would still
look normal. Team A proposed splitting them on #65 (comment 7753940142), and Team B agreed on #99
(comment 7755733616), adding that each adapter should state whether its reasoning tokens are
already inside its output total, with an unconfirmed state of its own and no double counting.

- `Stdin` gets `Prompt`. The runner goes by the value alone and refuses one it does not know as
  harness drift:
  - `Devnull`: stdin is the null device and nothing is written. A one-shot prompt, if any, is in
    argv or `Launch::files`.
  - `Pipe`: stream input only (`LaunchSpec::stream_input`). The runner writes only
    `WorkerAdapter::encode_user_message` lines, each followed by one `\n`, never raw text.
  - `Prompt`: a one-shot prompt on stdin, only for a spec with a `prompt` and without
    `stream_input`. The runner writes the prompt's bytes once, as given (no encoding, no added
    newline), then closes stdin. `encode_user_message` is not used for it.
  The doc comments on `LaunchSpec::prompt`, `LaunchSpec::stream_input` and
  `WorkerAdapter::encode_user_message` say the same. The serde value is `prompt`. Nothing
  serializes `Stdin` today: no fixture, store column or Mock scenario holds one.
- `ThinkingInOutput` (`Included`, `Excluded`, `Unknown`; default `Unknown`) and
  `WorkerAdapter::thinking_in_output()`, whose default body answers `Unknown`.
  `Usage::output_total` counts reasoning once by that statement: `output_tokens` when `Included`
  or `Unknown`, `output_tokens + thinking_tokens` when `Excluded`, and None when `Included` comes
  with `thinking_tokens` above `output_tokens` or the sum overflows (the caller takes such a
  report as drift). `Unknown` never adds `thinking_tokens`, so an unconfirmed CLI cannot have its
  reasoning counted twice; it may be undercounted until its adapter states otherwise.
- The doc comment on `Usage::input_tokens` writes down what the engine already assumes when it
  adds the counts (`orch-engine` `manager/cli.rs` on the S5a line, #87): input tokens hold no
  cached input, so an adapter whose CLI reports an inclusive total subtracts the cache counts, as
  #65's Codex adapter does with `cached_input_tokens`. agy's stay as reported, because whether
  its `input_tokens` hold `cache_read_tokens` is the reference's open P0-CONFIRM.
- What each adapter is expected to state, in its own lane's change: claude `Included`
  (Anthropic's usage counts thinking inside `output_tokens`; the adapter leaves
  `thinking_tokens` at 0), codex `Included` (OpenAI's usage counts `reasoning_output_tokens`
  inside `output_tokens`; the Codex response on the S5a line, `crates/orch/src/codex.rs`,
  already leaves them out of the ledger), agy `Unknown` (`agy.py` P0-CONFIRM, and the paid check
  `agy-r1-init` "thinking_tokens in output_tokens").

Why additive: no existing field, type or wire value changes. `Stdin` gains one value, `prompt`,
as a new member of a `#[non_exhaustive]` enum; the rest is a new enum, a trait method with a
default body and a new method. Every adapter, engine and test on every open branch builds as it
is. A field on `Capability` was the other place for the statement, but `Capability` is built by
struct literals (the claude, agy and codex `CAPABILITY` constants and the parity test's `cap()`),
so a new field would break each of them. The engine runner that writes stdin, the ledger that
reads `output_total` and the adapters' statements are not in this change; they land in their
lanes after it, and Codex keeps `Stdin::Pipe` until Team B's change moves it to `Prompt`.
`status_schema.json` and the 73 Mock scenarios do not change (no harness type is in them). The
frozen Python reference keeps "devnull" and "pipe".

Not here: a fallible `encode_user_message` (#65 asked for one, so that an adapter without stream
input could answer "unsupported"); changing its return type is a signature change and would need
a breaking note. Also not here: how the engine learns whether an adapter takes `stream_input` or
a `prompt` before `build_launch`, and whether agy's `input_tokens` hold `cache_read_tokens`, which
stays the open P0-CONFIRM it is in the reference.
