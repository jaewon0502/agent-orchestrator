//! Select an explicit test venv or make a private one from the CI tool cache.
//! Never change permissions on a shared interpreter or install packages here.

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
    std::env::var_os("GITHUB_ACTIONS")?;
    let dir = tempfile::tempdir().expect("private test venv");
    // The tool cache can be group writable. --copies gives the fixture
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
