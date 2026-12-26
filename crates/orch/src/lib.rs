//! Adapter bindings shared by the executable and its coupling tests.

pub mod codex;
pub mod planner;
pub mod probe;
#[cfg(test)]
mod test_program;
pub mod verifier;
pub mod workers;
