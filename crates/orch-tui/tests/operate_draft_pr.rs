//! A draft pull request on the screens (DESIGN.md §25.2, §25.6): where it can be chosen, why it
//! cannot, and the approval of one that everyone could read.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams, LandingTarget, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::{OPERATE, Rig, ko_with, scenario};
use serde_json::{Value, json};

const FINISHED: f64 = 35.0;

fn flat(text: &str) -> String {
    let words = text.replace('│', " ");
    words.split_whitespace().collect()
}

/// The page shows `text`, however its lines are cut.
fn shows(r: &mut Rig, text: &str) -> bool {
    flat(&r.draw()).contains(&flat(text))
}

fn landing_row(data: &mut Value) -> &mut Value {
    let rows = data["snapshot"]["todo"]["fyi"].as_array_mut().unwrap();
    let mut rows = rows.iter_mut();
    rows.find(|r| r["kind"] == "landing_pending").unwrap()
}

/// The landing menu of the finished goal.
fn menu(data: &Value) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (120, 60);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.idle();
    r.key('2');
    r.settle();
    r
}

#[test]
fn a_draft_pr_that_everyone_could_read_is_pushed_only_after_the_approval() {
    let mut data = scenario("s5_landing_draft_pr");
    data["snapshot"]["modes"]["locale"] = json!("en");
    let l = Locale::En;
    let mut r = Rig::home(&data);
    r.size = (120, 60);
    r.key('g');
    r.idle();
    r.key('2');
    r.settle();
    assert!(shows(&mut r, T::LandDraftWhat.text(l)));
    r.key('2');
    r.idle();
    let place = "origin (github.com/me/places) orch/G3";
    assert!(shows(&mut r, place) && shows(&mut r, "Commits: 9"));
    r.enter();
    r.idle();
    let landing = ActionParams::LandingApply {
        goal_id: "G3".into(),
        target: LandingTarget::DraftPr,
        branch: None,
    };
    assert_eq!(r.sent()[0].params, landing);
    // The page goes on with the question of the push itself, and its briefing says so too.
    assert!(shows(&mut r, T::PickPush.text(l)));
    r.press(KeyCode::Esc);
    r.settle();
    assert!(shows(&mut r, T::DraftWaits.text(l)));

    // The row of the home screen says where it goes, and Enter opens the page that asks.
    r.press(KeyCode::Esc);
    r.refresh();
    r.settle();
    r.key('1');
    r.settle();
    assert!(shows(&mut r, place));
    assert!(shows(&mut r, T::KeepPrivate.text(l)));
    r.enter();
    r.idle();
    r.key('2');
    r.settle();
    assert!(shows(&mut r, T::PickPush.text(l)) && shows(&mut r, place));
    r.key('1');
    r.idle();
    assert!(shows(&mut r, T::EveryoneReads.text(l)));
    assert!(shows(&mut r, T::HumanOnly.text(l)));
    assert!(shows(&mut r, place) && shows(&mut r, "Commits: 9"));
    r.enter();
    r.idle();
    let approve = ActionParams::Se4Decide {
        item_id: "se4_approval:G3".into(),
        decision: "approve".into(),
    };
    assert_eq!(r.sent()[2].params, approve);
    let url = "https://github.com/me/places/pull/7";
    assert!(shows(&mut r, url));
    r.press(KeyCode::Esc);
    r.press(KeyCode::Esc);
    r.refresh();
    r.settle();
    assert!(shows(&mut r, url));
}

#[test]
fn a_push_that_is_not_wanted_is_refused_in_the_same_place() {
    let mut r = menu(&scenario("s5_landing_draft_pr"));
    r.key('2');
    r.idle();
    r.enter();
    r.idle();
    assert!(shows(&mut r, T::KeepPrivateWhat.text(Locale::Ko)));
    r.key('2');
    r.idle();
    let refuse = ActionParams::Se4Decide {
        item_id: "se4_approval:G3".into(),
        decision: "reject".into(),
    };
    assert_eq!(r.sent()[2].params, refuse);
}

/// Without one to choose the menu says why. On the home screen only what went wrong is news.
#[test]
fn the_menu_says_why_no_draft_pr_can_be_chosen() {
    for (code, why, news) in [
        ("no_remote", T::DraftNoRemote, false),
        ("folder_config", T::DraftFolderConfig, false),
        ("no_gh", T::DraftNoGh, false),
        ("no_login", T::DraftNoLogin, false),
        ("no_access", T::DraftNoAccess, false),
        ("no_push", T::DraftNoPush, false),
        ("one_judge", T::DraftOneJudge, false),
        ("failed:no_login", T::DraftNoLogin, true),
        ("not_ready", T::DraftNotReady, true),
        ("changed", T::DraftChanged, true),
        ("no_base", T::DraftNoBase, true),
        ("branch_taken", T::DraftBranchTaken, true),
        ("push_failed", T::DraftPushFailed, true),
        ("pr_failed", T::DraftPrFailed, true),
    ] {
        let mut data = scenario("s5_landing_branch");
        landing_row(&mut data)["detail"] = json!({
            "text": format!("draft_pr:{code}"), "origin": "engine", "tainted": false,
            "truncated": false,
        });
        let mut r = menu(&data);
        assert!(shows(&mut r, why.text(Locale::Ko)), "{code}");
        assert!(!shows(&mut r, T::LandDraftWhat.text(Locale::Ko)));
        assert!(!shows(&mut r, "draft_pr"), "no code on the screen");
        let mut home = Rig::home(&data);
        home.size = (200, 60);
        home.key('2');
        home.settle();
        assert_eq!(shows(&mut home, why.text(Locale::Ko)), news, "{code}");
        assert!(!shows(&mut home, "draft_pr"));
    }
}

/// A newer engine can have a reason that this screen has no words for.
#[test]
fn a_reason_without_words_is_not_shown_as_its_code() {
    for code in ["draft_pr:from_tomorrow", "draft_pr:failed:from_tomorrow"] {
        let mut data = scenario("s5_landing_branch");
        landing_row(&mut data)["detail"] = json!({
            "text": code, "origin": "engine", "tainted": false, "truncated": false,
        });
        assert!(!shows(&mut menu(&data), "from_tomorrow"), "{code}");
        let mut home = Rig::home(&data);
        home.size = (200, 60);
        home.key('2');
        home.settle();
        assert!(!shows(&mut home, "from_tomorrow"), "{code}");
    }
}

/// The engine refuses each of these in the settings of the folder (§25.6).
#[test]
fn the_words_about_the_folder_name_every_setting_that_is_refused() {
    for l in [Locale::Ko, Locale::En] {
        let said = T::DraftFolderConfig.text(l);
        for name in [
            "core.sshCommand",
            "credential.helper",
            "proxy",
            "http.ssl*",
            "http.curloptResolve",
        ] {
            assert!(said.contains(name), "{l:?} {name}");
        }
    }
}

/// The menu calls it what the question and the reasons call it.
#[test]
fn a_draft_pr_has_one_name_in_each_language() {
    for (l, name) in [(Locale::Ko, "초안 PR"), (Locale::En, "Draft PR")] {
        assert_eq!(T::LandDraft.text(l), name);
        assert!(T::DraftNoGh.text(l).starts_with(name));
    }
}

/// A branch that somebody else has on the remote is offered under the name the engine suggests.
#[test]
fn a_taken_branch_is_offered_under_another_name() {
    let mut data = scenario("s5_landing_draft_pr");
    let moved = json!({
        "banner_id": "landing:G3", "kind": "landing", "expires_at": null,
        "message": {"key": "brief.landing.branch_moved", "text_args": {},
            "args": {"ref": "orch/G3", "suggest": "orch/G3-2"}},
    });
    data["snapshot"]["banners"]
        .as_array_mut()
        .unwrap()
        .push(moved);
    let mut r = menu(&data);
    let name = format!("{} · orch/G3-2", T::LandDraft.text(Locale::Ko));
    assert!(shows(&mut r, &name));
    r.key('2');
    r.idle();
    let there = ActionParams::LandingApply {
        goal_id: "G3".into(),
        target: LandingTarget::DraftPr,
        branch: Some("orch/G3-2".into()),
    };
    assert_eq!(r.sent()[0].params, there);
}

/// After an undo the home screen says what is still on the remote.
#[test]
fn what_an_undo_left_on_the_remote_is_told() {
    let mut data = scenario("s5_landing_draft_pr");
    let url = "https://github.com/me/places/pull/7";
    let left = json!({
        "banner_id": "remote:G3", "kind": "landing_remote", "expires_at": null,
        "message": {"key": "brief.landing.done_draft_pr", "args": {"ref": url}, "text_args": {}},
    });
    data["snapshot"]["banners"]
        .as_array_mut()
        .unwrap()
        .push(left);
    let mut r = Rig::start(&data, FINISHED, OPERATE);
    r.size = (160, 60);
    let told = ko_with(T::RemoteStays, &[("place", url)]);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.idle();
    r.press(KeyCode::End);
    assert!(shows(&mut r, &told));
}

/// Screen 1 says that everyone could read the draft PR, or why none can be chosen.
#[test]
fn the_design_says_what_the_remote_means_for_the_landing() {
    let ko = Locale::Ko;
    let origin = [("remote", "origin")];
    let public = ko_with(T::PublicRemote, &origin);
    let no_gh = ko_with(T::NoDraftGh, &origin);
    let cases = [
        (
            "draft_pr",
            true,
            json!("origin"),
            json!(true),
            Some(public.clone()),
        ),
        ("draft_pr", true, json!("origin"), json!(false), None),
        ("branch", true, json!("origin"), json!(true), None),
        (
            "branch",
            false,
            json!(null),
            json!(null),
            Some(T::NoDraftRemote.text(ko).to_owned()),
        ),
        ("branch", false, json!("origin"), json!(null), Some(no_gh)),
        (
            "branch",
            false,
            json!("origin"),
            json!(false),
            Some(T::NoDraftOther.text(ko).to_owned()),
        ),
    ];
    for (target, offered, remote, is_public, want) in cases {
        let mut data = scenario("s1_web");
        set_landing(&mut data, target, offered, &remote, &is_public);
        let mut r = Rig::start(&data, 7.0, OPERATE);
        r.size = (200, 90);
        if r.screen.open_goal().is_none() {
            r.key('g');
        }
        r.settle();
        // A push that everyone could read is told before the details are open.
        let folded = want.as_deref() == Some(public.as_str());
        assert_eq!(
            shows(&mut r, &public),
            folded,
            "{target} {remote} {is_public}"
        );
        r.key('s');
        r.settle();
        match &want {
            Some(want) => assert!(shows(&mut r, want), "{want}"),
            None => assert!(!shows(&mut r, "origin")),
        }
    }
}

/// Every design of the scenario lands so.
fn set_landing(v: &mut Value, target: &str, offered: bool, remote: &Value, public: &Value) {
    match v {
        Value::Object(all) => {
            for (key, value) in all {
                if key == "landing" && value.get("available").is_some() {
                    value["target"] = json!(target);
                    value["remote"] = remote.clone();
                    if !public.is_null() {
                        value["remote_public"] = public.clone();
                    }
                    let mut places = vec!["branch", "main"];
                    if offered {
                        places.push("draft_pr");
                    }
                    value["available"] = json!(places);
                }
                set_landing(value, target, offered, remote, public);
            }
        }
        Value::Array(all) => {
            for value in all {
                set_landing(value, target, offered, remote, public);
            }
        }
        _ => {}
    }
}
