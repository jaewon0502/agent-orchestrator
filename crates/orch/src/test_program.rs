//! Programs a unit test writes and then runs.

use std::path::Path;
use std::process::Command;

/// Write an executable through `sh`, so this process never holds it open for writing.
/// On Linux a file open for writing cannot be run (ETXTBSY), and a test thread that forks
/// while `fs::write` has it open passes that descriptor to its child until the child execs.
pub(crate) fn install(path: &Path, text: &str) {
    let status = Command::new("sh")
        .args([
            "-c",
            r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#,
            "sh",
            text,
        ])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}
