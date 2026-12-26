//! The control file templates `orch init` copies into a new control folder (DESIGN §19.4
//! item 1; port of the v4 reference `control/init.py`: `TEMPLATE_FILES`, `template_text`,
//! `_write_new` and the template part of `init`).
//!
//! The templates ship as files under the crate's `templates/control/`, the reference's own
//! texts but for the Codex guidance of `routes.toml` and `aliases.toml`: Codex is on, on the
//! ChatGPT subscription route (GA-6, DECISIONS_2026-12-09.md §4 item 2), where the
//! reference keeps it off with an example on an API route; for the reserve of
//! `policy.toml`, the 20% a new control folder starts with (§32.2, GA-7), where the
//! reference's holds 0; and for the named items of the rubric (§27.8 rule 13, GA-10). A file
//! already there is never written over, a link included, so a reserve the person set, 0
//! included, stays.
//!
//! The folders `orch init` makes (0700) and the ones it narrows back to 0700, the manager's
//! git config and the database are not here: they come with the paths of the config and
//! state roots (`paths.py`).

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

/// The template files, by their path under both `templates/control/` and the control folder.
pub const TEMPLATE_FILES: [&str; 5] = [
    "policy.toml",
    "routes.toml",
    "hosts.toml",
    "aliases.toml",
    "rubrics/default.md",
];

/// A file `orch init` writes is the user's alone.
pub const FILE_MODE: u32 = 0o600;

/// The shipped text of a template of [`TEMPLATE_FILES`].
#[must_use]
pub fn template_text(name: &str) -> Option<&'static str> {
    Some(match name {
        "policy.toml" => include_str!("../../templates/control/policy.toml"),
        "routes.toml" => include_str!("../../templates/control/routes.toml"),
        "hosts.toml" => include_str!("../../templates/control/hosts.toml"),
        "aliases.toml" => include_str!("../../templates/control/aliases.toml"),
        "rubrics/default.md" => include_str!("../../templates/control/rubrics/default.md"),
        _ => return None,
    })
}

/// Creates `path` holding `text`, with mode [`FILE_MODE`] whatever the umask. `false` when
/// anything is already there, a link included.
///
/// # Errors
/// Any other failure to create or write the file.
pub fn write_new(path: &Path, text: &str) -> io::Result<bool> {
    // `create_new` is `O_CREAT | O_EXCL`, which never follows a link: a link there, even one
    // to nothing, counts as a file there (the reference adds `O_NOFOLLOW`, which changes
    // nothing then).
    let opened = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    file.set_permissions(fs::Permissions::from_mode(FILE_MODE))?;
    file.write_all(text.as_bytes())?;
    Ok(true)
}

/// The templates [`write_templates`] wrote and the files it left as they were.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub written: Vec<PathBuf>,
    pub kept: Vec<PathBuf>,
}

/// Writes each template the control folder `control` lacks, in [`TEMPLATE_FILES`] order. The
/// folder and its `rubrics` folder must be there.
///
/// # Errors
/// What [`write_new`] lets out; the templates before it stay written.
pub fn write_templates(control: &Path) -> io::Result<Written> {
    let mut out = Written::default();
    for name in TEMPLATE_FILES {
        let path = control.join(name);
        let text = template_text(name).expect("a template of the list");
        if write_new(&path, text)? {
            out.written.push(path);
        } else {
            out.kept.push(path);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn every_listed_template_ships_and_no_other() {
        for name in TEMPLATE_FILES {
            assert!(template_text(name).is_some_and(|t| !t.is_empty()), "{name}");
        }
        assert_eq!(template_text("rubrics/strict.md"), None);
    }

    #[test]
    fn a_template_never_replaces_a_file_or_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path();
        fs::create_dir(control.join("rubrics")).unwrap();
        fs::write(control.join("policy.toml"), "# mine\n").unwrap();
        symlink(dir.path().join("elsewhere"), control.join("hosts.toml")).unwrap();
        let got = write_templates(control).unwrap();
        assert_eq!(
            got.written,
            ["routes.toml", "aliases.toml", "rubrics/default.md"].map(|n| control.join(n))
        );
        assert_eq!(
            got.kept,
            ["policy.toml", "hosts.toml"].map(|n| control.join(n))
        );
        assert_eq!(
            fs::read_to_string(control.join("policy.toml")).unwrap(),
            "# mine\n"
        );
        assert!(!dir.path().join("elsewhere").exists());
        for name in &got.written {
            let mode = fs::metadata(name).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, FILE_MODE, "{}", name.display());
        }
        assert_eq!(
            fs::read_to_string(control.join("routes.toml")).unwrap(),
            template_text("routes.toml").unwrap()
        );
        // Run again: nothing more is written.
        let again = write_templates(control).unwrap();
        assert!(again.written.is_empty() && again.kept.len() == TEMPLATE_FILES.len());
    }

    /// The shipped templates with the agy model filled in, by file name.
    fn filled_templates() -> std::collections::BTreeMap<String, String> {
        let mut files: std::collections::BTreeMap<String, String> = TEMPLATE_FILES
            .iter()
            .map(|n| ((*n).to_owned(), template_text(n).unwrap().to_owned()))
            .collect();
        edit(
            &mut files,
            "aliases.toml",
            "model = \"\"\nvendor = \"google\"",
            "model = \"gemini-test\"\nvendor = \"google\"",
        );
        files
    }

    fn edit(
        files: &mut std::collections::BTreeMap<String, String>,
        name: &str,
        from: &str,
        to: &str,
    ) {
        let text = files.get_mut(name).unwrap();
        assert_eq!(text.matches(from).count(), 1, "{name}: {from}");
        *text = text.replace(from, to);
    }

    /// GA-6: the commented Codex example of `routes.toml` and `aliases.toml`, uncommented and
    /// its model named, is an offering on the ChatGPT subscription route that `orch policy
    /// apply` takes. Left as shipped, there is no Codex offering.
    #[test]
    fn the_codex_example_uncommented_is_the_subscription_route() {
        use crate::policy::control::{apply_problems, parse_control};
        let shipped = parse_control(&filled_templates()).expect("a good bundle");
        assert!(shipped.offerings().iter().all(|o| o.harness != "codex"));

        let mut files = filled_templates();
        edit(
            &mut files,
            "aliases.toml",
            "# [harness.codex.writer]\n# model = \"\"\n# vendor = \"openai\"\n",
            "[harness.codex.writer]\nmodel = \"codex-test\"\nvendor = \"openai\"\n",
        );
        edit(
            &mut files,
            "routes.toml",
            "  # { harness = \"codex\", route = \"codex_chatgpt\"",
            "  { harness = \"codex\", route = \"codex_chatgpt\"",
        );
        let config = parse_control(&files).expect("a good bundle");
        assert_eq!(apply_problems(&config), []);
        let codex: Vec<_> = config
            .offerings()
            .into_iter()
            .filter(|o| o.harness == "codex")
            .collect();
        assert_eq!(codex.len(), 1, "{codex:?}");
        let o = &codex[0];
        assert_eq!(o.id, "codex.codex_chatgpt.writer.high");
        assert_eq!(
            [&o.model, &o.model_vendor, &o.limit_owner],
            ["codex-test", "openai", "openai:subscription"]
        );
        assert!(config.role("build").iter().any(|b| b.id == o.id));
    }

    #[test]
    fn a_missing_rubrics_folder_stops_with_the_files_before_it_written() {
        let dir = tempfile::tempdir().unwrap();
        let err = write_templates(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(dir.path().join("aliases.toml").is_file());
    }
}
