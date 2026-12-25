//! Commands as a person pastes them into a shell.

use std::fmt::Write;

use orch_contract::CommandSpec;
use orch_contract::text::is_terminal_safe;

/// `shlex.join`, as the reference quotes, except that a word with `=` at its start is quoted
/// too: zsh reads it as the path of a command.
pub(crate) fn join(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && !arg.starts_with('=')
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
/// current one, with its environment, and with `stdin` as its input. It is always one line that
/// a terminal draws as it is, so line breaks and control characters are spelled for `printf`.
pub(crate) fn line(run: &CommandSpec, stdin: Option<&str>) -> String {
    let quoted = |text: &str| join(&[text.to_owned()]);
    // zsh reads `=` after `=` or `:` in a value, too, as the path of a command.
    let value = |text: &str| match quoted(text) {
        bare if text.contains('=') && bare == text => format!("'{text}'"),
        done => done,
    };
    let cd = if run.cwd == "." {
        String::new()
    } else {
        format!("cd {} && ", quoted(&run.cwd))
    };
    let input = stdin.map_or_else(String::new, |text| {
        format!("printf '{}' | ", printf_format(text))
    });
    let env: String = run
        .env
        .iter()
        .map(|v| format!("{}={} ", v.name, value(&v.value)))
        .collect();
    let line = format!("{cd}{input}{env}{}", join(&run.argv));
    if line.chars().all(drawn) {
        return line;
    }
    // A quoted word holds such a character: the shell reads the whole line back from printf.
    format!("eval \"$(printf '{}')\"", printf_format(&line))
}

/// Whether `c` may stand in a one-line command that a terminal draws as it is.
fn drawn(c: char) -> bool {
    c != '\n' && is_terminal_safe(c.encode_utf8(&mut [0; 4]))
}

/// A `printf` format, to go between single quotes, that writes exactly the bytes of `text`.
fn printf_format(text: &str) -> String {
    let mut out = String::new();
    for (at, c) in text.char_indices() {
        match c {
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            // A quote would end the quoting, fish reads two backslashes inside it as one, `!`
            // expands history where a person types, and a leading `-` reads as an option.
            c if drawn(c) && !matches!(c, '\'' | '\\' | '!') && (at, c) != (0, '-') => out.push(c),
            c => {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    let _ = write!(out, "\\{byte:03o}");
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use orch_contract::text::is_terminal_safe;
    use serde_json::json;

    use super::*;

    fn spec(argv: &[&str], env: &[(&str, &str)]) -> CommandSpec {
        let env: Vec<_> = env
            .iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect();
        serde_json::from_value(json!({
            "argv": argv, "cwd": ".", "env": env, "timeout_s": 60, "display": "",
        }))
        .unwrap()
    }

    /// What `pasted` writes in each shell a person may paste it into, as far as this machine
    /// has them. It must be one line that the screen draws as it is.
    fn output(pasted: &str) -> Vec<(&'static str, Vec<u8>)> {
        assert!(
            !pasted.contains('\n') && is_terminal_safe(pasted),
            "{pasted:?}"
        );
        ["/bin/sh", "/bin/dash", "/bin/bash", "/bin/zsh"]
            .into_iter()
            .filter(|shell| Path::new(shell).exists())
            .map(|shell| {
                let mut command = Command::new(shell);
                if shell.ends_with("zsh") {
                    command.arg("-f");
                }
                (shell, command.args(["-c", pasted]).output().unwrap().stdout)
            })
            .collect()
    }

    #[test]
    fn a_word_that_zsh_reads_as_a_command_path_is_quoted() {
        let argv: Vec<_> = ["echo", "1", "==", "a=b"].map(str::to_owned).into();
        let shown = join(&argv);
        assert_eq!(shown, "echo 1 '==' a=b");
        for (shell, out) in output(&shown) {
            assert_eq!(out, b"1 == a=b\n", "{shell}");
        }
    }

    #[test]
    fn a_pasted_line_feeds_the_proved_input_byte_for_byte() {
        for input in [
            "",
            "oat milk",
            "add milk\nlist\n",
            "100% %s \\n \\ 'a' \"b\" $HOME `x` $(y) !",
            "-n",
            "\tcol\r\n\u{1b}[31m\u{7}\u{7f}\0end",
            "우유 두 팩\n",
            r#"{"text":"a\nb"}"#,
            "a\u{200b}b\u{2028}c\u{202e}d\u{9b}",
        ] {
            let pasted = line(&spec(&["cat"], &[]), Some(input));
            // fish reads two backslashes inside single quotes as one.
            assert!(!pasted.contains(r"\\"), "{pasted:?}");

            for (shell, stdout) in output(&pasted) {
                assert_eq!(stdout, input.as_bytes(), "{shell}: {pasted:?}");
            }
        }
    }

    #[test]
    fn a_pasted_line_keeps_line_breaks_in_arguments_and_the_environment() {
        let script = "printf '%s|' \"$V\" \"$@\"\ncat";
        let run = spec(
            &["sh", "-c", script, "0", "a\nb", "end\n", "it's 100%!"],
            &[("V", "1\n2")],
        );

        let pasted = line(&run, Some("3\n"));

        for (shell, stdout) in output(&pasted) {
            assert_eq!(
                String::from_utf8_lossy(&stdout),
                "1\n2|a\nb|end\n|it's 100%!|3\n",
                "{shell}: {pasted:?}"
            );
        }
    }

    /// zsh reads a word that starts with `=` as the path of a command, in a value after `=` or
    /// `:` too.
    #[test]
    fn a_pasted_line_keeps_equals_signs_in_every_shell() {
        let run = spec(
            &[
                "sh",
                "-c",
                "printf '%s|' \"$V\" \"$W\" \"$@\"",
                "0",
                "==",
                "=ls",
                "a=b",
            ],
            &[("V", "=ls"), ("W", "x:=ls")],
        );

        let pasted = line(&run, None);

        for (shell, stdout) in output(&pasted) {
            assert_eq!(
                String::from_utf8_lossy(&stdout),
                "=ls|x:=ls|==|=ls|a=b|",
                "{shell}: {pasted:?}"
            );
        }
    }
}
