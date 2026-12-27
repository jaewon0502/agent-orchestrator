//! The packages of a design in a Cargo workspace whose top is no package of its own: they go
//! into the members that the work zones are in (DESIGN.md §25.3). Cargo itself runs, on a
//! registry in a folder.

use super::*;
use crate::manager::envcache::tests::workspace;

/// Screen 2 over that workspace, for a design with `packages` and one zone for each of `zones`.
fn prepared(files: &[(&str, &str)], packages: &[&str], zones: &[&str]) -> Test<Option<Room>> {
    let Some(python) = crate::manager::local::test_python::python() else {
        return Ok(None);
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    room.python = python.to_path_buf();
    room.speaks(&["rust"])?;
    let source = existing(&room)?;
    for (name, text) in files {
        let file = source.join(name);
        fs::create_dir_all(file.parent().ok_or("folder")?)?;
        fs::write(file, text)?;
    }
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "Start"]);

    let mut answer: serde_json::Value = serde_json::from_str(&rust_design())?;
    let named = |name: &&str| json!({"name": name, "versions": null});
    answer["packages"] = packages.iter().map(named).collect();
    let zone =
        |(at, path): (usize, &&str)| json!({"id": format!("z{at}"), "name": "Z", "paths": [path]});
    answer["zones"] = zones.iter().enumerate().map(zone).collect();
    answer["skeleton"] = json!([]);
    let script = Script::new(&[NO_QUESTIONS, &answer.to_string()]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    Ok(Some(room))
}

/// The files of the project that the preparation changed, with what is in them.
fn changed(room: &Room, files: &[(&str, &str)]) -> Test<Vec<(String, String)>> {
    let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
    let mut changed = Vec::new();
    for (name, entry) in git.ls_tree(&main_tree(&git).ok_or("no main")?)? {
        let name = name.into_string().map_err(|_| "a name")?;
        let text = git.blob_text(&entry.oid, 4096)?.text;
        if !files.contains(&(name.as_str(), text.as_str())) {
            changed.push((name, text));
        }
    }
    Ok(changed)
}

#[test]
fn the_packages_of_a_design_go_into_the_members_its_zones_are_in() -> Test {
    let files = workspace();
    let (a, b) = ("crates/a/Cargo.toml", "crates/b/Cargo.toml");
    for (zones, into) in [
        (&["crates/a/src/**", "docs/page.js"][..], &[a][..]),
        (&["crates/a/src/**", "crates/b/**"], &[a, b]),
        // A crate that the goal is to make: nothing can be added yet, and nothing stops.
        (&["crates/new/**"], &[]),
    ] {
        let Some(room) = prepared(&files, &["tiny", "small"], zones)? else {
            return Ok(());
        };
        let session = room.goal().session;
        assert_eq!(session.phase, GoalPhase::Planning, "{:?}", session.prepare);
        let changed = changed(&room, &files)?;
        let names: Vec<_> = changed.iter().map(|(name, _)| name.as_str()).collect();
        let lock = (!into.is_empty()).then_some("Cargo.lock");
        assert_eq!(
            names,
            lock.into_iter()
                .chain(into.iter().copied())
                .collect::<Vec<_>>()
        );
        // Where they went is written down, and so is what found no place.
        let kept = read::kv_get(&room.db, &format!("goal:{}:design_packages", room.goal))?;
        let kept = kept.ok_or("no record")?;
        let counts = ["added", "left_out"].map(|k| kept[k].as_array().map_or(0, Vec::len));
        assert_eq!(
            counts,
            if into.is_empty() { [0, 2] } else { [2, 0] },
            "{kept}"
        );
        assert_eq!(kept["by"], "human");
        for (name, text) in &changed {
            assert!(
                text.contains("tiny") && text.contains("small"),
                "{name}: {text}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_package_that_is_not_there_still_stops_the_preparation_and_says_so() -> Test {
    let Some(room) = prepared(&workspace(), &["tiny", "nowhere"], &["crates/a/**"])? else {
        return Ok(());
    };
    let session = room.goal().session;
    assert_eq!(session.phase, GoalPhase::PrepFailed);
    let shown = session.prepare.ok_or("no progress")?;
    let detail = shown.failed_detail.ok_or("no detail")?;
    assert_eq!(detail.key, MessageKey::PrepareDetailInstallFailed);
    let log: String = shown.log_tail.iter().map(|l| l.text.as_str()).collect();
    assert!(log.contains("`nowhere` could not be found"), "{log}");
    Ok(())
}

#[test]
fn a_top_folder_that_is_a_package_gets_them_as_before() -> Test {
    let mut files = workspace();
    let top = "[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
               [workspace]\nmembers = [\"crates/*\"]\n";
    files.retain(|(name, _)| !["Cargo.toml", "Cargo.lock"].contains(name));
    files.extend([("Cargo.toml", top), ("src/lib.rs", "")]);
    let Some(room) = prepared(&files, &["tiny"], &["crates/a/src/**"])? else {
        return Ok(());
    };
    assert_eq!(room.phase(), GoalPhase::Planning);
    let names: Vec<_> = changed(&room, &files)?
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(names, ["Cargo.lock", "Cargo.toml"]);
    Ok(())
}
