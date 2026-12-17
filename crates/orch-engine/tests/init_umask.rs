//! A template `orch init` writes has mode 0600 whatever the umask (`policy::init::write_new`,
//! as the reference's `_write_new` sets it with `fchmod`). The umask is the process's, so this
//! binary holds this one test and no other test runs beside it.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use orch_engine::policy::init::{FILE_MODE, write_new};

#[test]
fn a_new_file_is_0600_under_a_umask_that_takes_owner_bits() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("policy.toml");
    // SAFETY: umask only swaps the process's file mode mask; nothing else runs here.
    let old = unsafe { libc::umask(0o277) };
    let written = write_new(&path, "x = 1\n");
    // SAFETY: as above.
    unsafe { libc::umask(old) };
    assert!(written.expect("written"));
    let mode = fs::metadata(&path).expect("there").permissions().mode() & 0o777;
    assert_eq!(mode, FILE_MODE);
    assert_eq!(fs::read_to_string(&path).expect("readable"), "x = 1\n");
}
