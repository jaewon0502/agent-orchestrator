/// Use an explicitly selected local venv or the interpreter CI provisions
/// with pytest. A missing interpreter on CI is a test setup error.
pub fn python() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("ORCH_TEST_PYTHON") {
        return Some(path.into());
    }
    std::env::var_os("GITHUB_ACTIONS")?;
    Some(
        std::env::split_paths(&std::env::var_os("PATH").expect("CI PATH"))
            .filter(|p| p.is_absolute())
            .map(|p| p.join("python3"))
            .find(|p| p.is_file())
            .expect("CI Python with pytest"),
    )
}
