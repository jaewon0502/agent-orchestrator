//! Hand text or a folder to the editor chosen by the user (§25.2, §25.5, §26.10). The caller has
//! suspended the terminal, which the editor inherits.
use std::{io, path::Path};

#[cfg(unix)]
pub(crate) fn edit(text: &str) -> io::Result<Option<String>> {
    edit_with(text, &editor()?, |command| Ok(command.status()?.success()))
}

/// Edit private copies of these files together, and read them back in the same order. `None`
/// when the editor says that it failed, such as after `:cq`.
#[cfg(unix)]
pub(crate) fn edit_files(files: &[(&str, &str)]) -> io::Result<Option<Vec<String>>> {
    files_with(files, &editor()?, |command| Ok(command.status()?.success()))
}

/// Open a folder where it is.
#[cfg(unix)]
pub(crate) fn open(path: &Path) -> io::Result<bool> {
    let editor = editor()?;
    let (program, args) = command(&editor)?;
    let path = std::path::absolute(path)?;
    let status = std::process::Command::new(program)
        .args(args)
        .arg(path)
        .status()?;
    Ok(status.success())
}

#[cfg(not(unix))]
pub(crate) fn edit(_: &str) -> io::Result<Option<String>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
pub(crate) fn edit_files(_: &[(&str, &str)]) -> io::Result<Option<Vec<String>>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
pub(crate) fn open(_: &Path) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
fn editor() -> io::Result<String> {
    match std::env::var("EDITOR") {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => Ok("vi".into()),
        Err(std::env::VarError::NotUnicode(_)) => Err(io::ErrorKind::InvalidInput.into()),
    }
}

#[cfg(unix)]
fn command(editor: &str) -> io::Result<(String, Vec<String>)> {
    let mut words = shlex::split(editor)
        .ok_or(io::ErrorKind::InvalidInput)?
        .into_iter();
    let program = words.next().filter(|p| !p.is_empty());
    Ok((program.ok_or(io::ErrorKind::InvalidInput)?, words.collect()))
}

#[cfg(unix)]
fn edit_with(
    text: &str,
    editor: &str,
    run: impl FnOnce(&mut std::process::Command) -> io::Result<bool>,
) -> io::Result<Option<String>> {
    let saved = files_with(&[("paste.txt", text)], editor, run)?;
    Ok(saved.and_then(|mut files| files.pop()))
}

#[cfg(unix)]
fn files_with(
    files: &[(&str, &str)],
    editor: &str,
    run: impl FnOnce(&mut std::process::Command) -> io::Result<bool>,
) -> io::Result<Option<Vec<String>>> {
    use super::editor::MAX_BYTES;
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::fs::{File, Permissions};
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if files.iter().any(|(_, text)| text.len() > MAX_BYTES) {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let (program, args) = command(editor)?;
    let dir = tempfile::Builder::new()
        .prefix("orch-edit-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let private_dir = open(
        dir.path(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for (name, text) in files {
        File::from(openat(
            &private_dir,
            *name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?)
        .write_all(text.as_bytes())?;
    }

    // status() inherits the terminal. The only appended arguments are the absolute file paths.
    let at = std::path::absolute(dir.path())?;
    let paths = files.iter().map(|(name, _)| at.join(name));
    if !run(std::process::Command::new(program).args(args).args(paths))? {
        return Ok(None);
    }

    let read = |name: &str| -> io::Result<String> {
        // Editors may rename a new inode into place. Verify the opened descriptor and bound the
        // actual read even if a writer grows the file after metadata was checked.
        let file = File::from(openat(
            &private_dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let info = file.metadata()?;
        if !info.is_file() || info.nlink() != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if info.len() > MAX_BYTES as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
    };
    files
        .iter()
        .map(|(name, _)| read(name))
        .collect::<io::Result<_>>()
        .map(Some)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{edit_with, files_with, io};
    use crate::interaction::editor::MAX_BYTES;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::{Path, PathBuf},
    };

    const ORIGINAL: &str = "hello 한글\n🙂";
    const EDITOR: &str = r#"'fake editor' --wait 'literal $x;*'"#;

    fn fake_editor(save: impl FnOnce(&Path) -> io::Result<bool>) -> io::Result<Option<String>> {
        let mut location = PathBuf::new();
        let result = edit_with(ORIGINAL, EDITOR, |command| {
            assert_eq!(command.get_program(), "fake editor");
            let mut args = command.get_args();
            assert_eq!(args.next().unwrap(), "--wait");
            assert_eq!(args.next().unwrap(), "literal $x;*");
            let path = Path::new(args.next().unwrap());
            assert!(path.is_absolute() && args.next().is_none());
            location = path.parent().unwrap().to_owned();
            assert_eq!(location.metadata()?.permissions().mode() & 0o777, 0o700);
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::read_to_string(path)?, ORIGINAL);
            save(path)
        });
        assert!(!location.as_os_str().is_empty());
        assert!(!location.try_exists().unwrap());
        result
    }

    #[test]
    fn edited_bytes_survive_atomic_save_and_a_successful_empty_save() {
        for text in ["다음 줄\n👨‍👩‍👧", ""] {
            let result = fake_editor(|path| {
                let replacement = path.with_extension("new");
                fs::write(&replacement, text)?;
                fs::rename(replacement, path)?;
                Ok(true)
            })
            .unwrap();
            assert_eq!(result.as_deref(), Some(text));
        }
    }

    #[test]
    fn cancellation_and_launch_failure_discard_output_and_clean_up() {
        assert_eq!(
            fake_editor(|path| {
                fs::write(path, "discard")?;
                Ok(false)
            })
            .unwrap(),
            None
        );
        let error = fake_editor(|_| Err(io::ErrorKind::NotFound.into())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        for editor in ["", "''", "unmatched '"] {
            let error = edit_with(ORIGINAL, editor, |_| panic!("unexpected launch")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn only_bounded_utf8_is_returned() {
        let limit = "한".repeat(MAX_BYTES / 3) + "a";
        assert_eq!(limit.len(), MAX_BYTES);
        assert_eq!(
            fake_editor(|p| {
                fs::write(p, &limit)?;
                Ok(true)
            })
            .unwrap(),
            Some(limit)
        );
        for (bytes, expected) in [
            (vec![b'x'; MAX_BYTES + 1], io::ErrorKind::FileTooLarge),
            (vec![0xff], io::ErrorKind::InvalidData),
        ] {
            let error = fake_editor(|path| {
                fs::write(path, bytes)?;
                Ok(true)
            })
            .unwrap_err();
            assert_eq!(error.kind(), expected);
            assert!(!error.to_string().contains(ORIGINAL));
        }
        let error = edit_with(&"x".repeat(MAX_BYTES + 1), EDITOR, |_| {
            panic!("unexpected launch")
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    }

    #[test]
    fn several_files_open_together_and_come_back_in_order() {
        let files = [("design.toml", "a = 1\n"), ("design.md", ORIGINAL)];
        let saved = files_with(&files, EDITOR, |command| {
            let paths: Vec<_> = command.get_args().skip(2).map(PathBuf::from).collect();
            assert_eq!(paths.len(), 2);
            assert!(paths[0].ends_with("design.toml") && paths[1].ends_with("design.md"));
            assert_eq!(fs::read_to_string(&paths[1])?, ORIGINAL);
            fs::write(&paths[0], "a = 2\n")?;
            Ok(true)
        })
        .unwrap();
        assert_eq!(saved, Some(vec!["a = 2\n".into(), ORIGINAL.into()]));
    }

    #[test]
    fn reject_links_missing_files_and_special_files_after_save() {
        for replacement in ["symlink", "dangling", "hardlink", "missing", "fifo"] {
            let result = fake_editor(|path| {
                let original = path.with_extension("old");
                fs::rename(path, &original)?;
                match replacement {
                    "symlink" => symlink(&original, path)?,
                    "dangling" => symlink(path.with_extension("absent"), path)?,
                    "hardlink" => fs::hard_link(&original, path)?,
                    "fifo" => {
                        assert!(
                            std::process::Command::new("mkfifo")
                                .arg(path)
                                .status()?
                                .success()
                        );
                    }
                    _ => {}
                }
                Ok(true)
            });
            assert!(result.is_err(), "{replacement}");
        }
    }
}
