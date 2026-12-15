//! Select an explicit test venv or make a private one from `python3` with pytest.
//! Never change permissions on a shared interpreter or install packages here.
//! Without pytest these tests fail, unless `ORCH_SKIP_PYTEST_TESTS` asks to skip them.

use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Python {
    path: PathBuf,
    _dir: Option<tempfile::TempDir>,
}

impl std::ops::Deref for Python {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

pub fn python() -> Option<Python> {
    if let Some(path) = std::env::var_os("ORCH_TEST_PYTHON") {
        return Some(Python {
            path: path.into(),
            _dir: None,
        });
    }
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        if std::env::var_os("ORCH_SKIP_PYTEST_TESTS").is_some() {
            return None;
        }
        let found = Command::new("python3")
            .args(["-I", "-B", "-c", "import pytest"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(
            found,
            "this test needs python3 with pytest: install pytest, set ORCH_TEST_PYTHON to such \
             an interpreter, or set ORCH_SKIP_PYTEST_TESTS=1 to skip the pytest-backed tests"
        );
    }
    let dir = tempfile::tempdir().expect("private test venv");
    // A CI tool cache can be group writable. --copies gives the fixture
    // its own executable, which must pass the normal mode checks. Share
    // only the packages installed for this job (including pinned pytest).
    let status = Command::new("python3")
        .args([
            "-I",
            "-B",
            "-c",
            concat!(
                "import pathlib, pytest, sys, venv\n",
                "root = pathlib.Path(sys.argv[1])\n",
                "builder = venv.EnvBuilder(with_pip=False, symlinks=False)\n",
                "builder.create(root)\n",
                "site = next((root/'lib').glob('python*/site-packages'))\n",
                "packages = pathlib.Path(pytest.__file__).resolve().parents[1]\n",
                "(site/'ci-packages.pth').write_text(str(packages) + '\\n', encoding='utf-8')\n"
            ),
        ])
        .arg(dir.path())
        .current_dir(dir.path())
        .status()
        .expect("start CI Python");
    assert!(
        status.success(),
        "cannot prepare private CI pytest environment"
    );
    Some(Python {
        path: dir.path().join("bin/python3"),
        _dir: Some(dir),
    })
}
