kind: additive

0-B, first step (`c/rust-workspace`): the Cargo workspace creates the contract crates
`orch-contract` and `orch-harness` as empty libraries (a crate doc comment only). No type,
function or feature yet; the §27 types, the round-trip tests and the `schema` feature come in
the next 0-B change. `contract_version_file` in `.github/lanes.toml` still points at the
Python reference until that change decides where `CONTRACT_VERSION` is computed.
