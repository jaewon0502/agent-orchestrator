//! Commands as a person pastes them into a shell.

use orch_contract::CommandSpec;

/// `shlex.join`, as the reference quotes.
pub(crate) fn join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The shell line that runs `run` the way it was proved: in its folder when that is not the
/// current one, with its environment, and with `stdin` as its input.
pub(crate) fn line(run: &CommandSpec, stdin: Option<&str>) -> String {
    let quoted = |text: &str| join(&[text.to_owned()]);
    let cd = if run.cwd == "." {
        String::new()
    } else {
        format!("cd {} && ", quoted(&run.cwd))
    };
    let input = stdin.map_or_else(String::new, |text| format!("printf %s {} | ", quoted(text)));
    let env: String = run
        .env
        .iter()
        .map(|v| format!("{}={} ", v.name, quoted(&v.value)))
        .collect();
    format!("{cd}{input}{env}{}", join(&run.argv))
}
