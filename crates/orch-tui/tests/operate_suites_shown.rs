//! Which parts of a repository with several languages are checked, and which are not and why
//! (DESIGN.md §25.2, §25.3, §25.6). Every folder is read from its own field.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const WIDTHS: [u16; 4] = [48, 80, 100, 160];

fn still(name: &str, locale: Locale) -> Value {
    let mut data = scenario(name);
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data
}

fn page(data: &Value, width: u16) -> Rig {
    sized(data, (width, 90))
}

fn sized(data: &Value, size: (u16, u16)) -> Rig {
    let mut r = Rig::home(data);
    r.size = size;
    r.settle();
    r.draw_goal();
    r.settle();
    r
}

/// A line may be wrapped anywhere on a narrow screen.
fn joined(text: &str) -> String {
    text.split_whitespace().collect()
}

fn says(shown: &str, texts: &[&str], width: u16) {
    for text in texts {
        assert!(
            joined(shown).contains(&joined(text)),
            "{width} {text}\n{shown}"
        );
    }
}

fn never(shown: &str, texts: &[&str], width: u16) {
    for text in texts {
        assert!(
            !joined(shown).contains(&joined(text)),
            "{width} {text}\n{shown}"
        );
    }
}

/// The last list that the engine sends while it prepares: one suite for each reason.
fn three() -> Value {
    let data = scenario("s2_suites_left_out");
    let mut steps = data["script"].as_array().unwrap().iter().rev();
    let last = steps.find(|s| s["event"]["suites_left_out"].is_array());
    last.unwrap()["event"]["suites_left_out"].clone()
}

const REASONS: [(Locale, [&str; 3]); 2] = [
    (
        Locale::Ko,
        [
            "[작업자] legacy · jest · 다시 넣기 전까지 제외됨",
            "[작업자] worker · go · go 도구가 없어 이번 검사에서 뺐어요.",
            "[작업자] tools · pytest · [작업자] tools의 테스트를 불러오지 못해 이번 검사에서 뺐어요.",
        ],
    ),
    (
        Locale::En,
        [
            "[Worker] legacy · jest · Left out until you put it back",
            "[Worker] worker · go · go is not installed",
            "[Worker] tools · pytest · The tests of [Worker] tools could not be loaded",
        ],
    ),
];

#[test]
fn the_preparation_names_every_suite_left_out_with_its_own_reason() {
    for (locale, reasons) in REASONS {
        for width in WIDTHS {
            let mut data = still("s2_suites_left_out", locale);
            let list = three();
            let prepare = &mut data["snapshot"]["phase0"][0]["prepare"];
            let other = scenario("s2_suites_after_reconnect");
            *prepare = other["snapshot"]["phase0"][0]["prepare"].clone();
            prepare["skipped_detail"] = list[2]["detail"].clone();
            prepare["suites_left_out"] = list;
            let shown = page(&data, width).draw();
            says(&shown, &reasons, width);
            // The last reason is said once, beside its suite.
            let [_, _, last] = reasons;
            let last = joined(last.rsplit(" · ").next().unwrap());
            assert_eq!(joined(&shown).matches(&last).count(), 1, "{width}\n{shown}");
        }
    }
}

/// Not known is not none, and the one reason that is known is still said.
#[test]
fn a_list_that_is_not_known_is_not_an_empty_one() {
    let mut data = still("s2_suites_after_reconnect", Locale::Ko);
    let prepare = &mut data["snapshot"]["phase0"][0]["prepare"];
    prepare.as_object_mut().unwrap().remove("suites_left_out");
    let shown = page(&data, 160).draw();
    says(&shown, &["잠금 파일([작업자] api/uv.lock)이 없어"], 160);
    never(&shown, &["· pytest ·", "검사 못 돌림", "제외됨"], 160);
}

#[test]
fn a_plan_that_waits_to_start_names_them_while_it_is_folded() {
    let short = [
        (
            Locale::Ko,
            [
                "[작업자] worker · go, tools · pytest · 검사 못 돌림",
                "[작업자] legacy · jest · 다시 넣기 전까지 제외됨",
            ],
        ),
        (
            Locale::En,
            [
                "[Worker] worker · go, tools · pytest · could not run",
                "[Worker] legacy · jest · Left out until you put it back",
            ],
        ),
    ];
    for ((locale, short), (_, reasons)) in short.into_iter().zip(REASONS) {
        for width in WIDTHS {
            let mut data = still("s3_plan_facts", locale);
            let session = scenario("s3_plan_facts")["script"][0]["event"]["session"].take();
            data["snapshot"]["goals"][0]["phase"] = session["phase"].clone();
            data["snapshot"]["phase0"][0] = session;
            data["snapshot"]["phase0"][0]["prepare"]["suites_left_out"] = three();
            let mut r = page(&data, width);
            let shown = r.draw();
            says(&shown, &short, width);
            never(&shown, &reasons[1..], width);
            r.key('s');
            r.settle();
            let shown = r.draw();
            says(&shown, &reasons, width);
            never(&shown, &short[..1], width);
            assert!(r.none_sent());
        }
    }
}

#[test]
fn the_briefing_and_the_landing_say_what_was_not_checked() {
    let texts = [
        (
            Locale::Ko,
            [
                "[작업자] worker · go · go 도구가 없어",
                "[작업자] legacy · jest · 다시 넣기 전까지 제외됨",
                "[작업자] worker · go · 검사 못 돌림",
            ],
        ),
        (
            Locale::En,
            [
                "[Worker] worker · go · go is not installed",
                "[Worker] legacy · jest · Left out until you put it back",
                "[Worker] worker · go · could not run",
            ],
        ),
    ];
    for (locale, [why, off, short]) in texts {
        for width in WIDTHS {
            let data = still("s5_requirements", locale);
            let mut r = page(&data, width);
            says(&r.draw(), &[why, off], width);
            r.key('2');
            r.settle();
            let shown = r.draw();
            says(&shown, &[short, off], width);
            never(&shown, &[why], width);
            assert!(r.none_sent());
        }
    }
}

/// The design of `s1_web` with four suites, of which one is off, and a package in a folder.
fn parts(locale: Locale) -> Value {
    let mut data = still("s1_web", locale);
    let mut session = scenario("s1_web")["script"][0]["event"]["session"].take();
    let from = scenario("s2_suites_left_out");
    let from = &from["snapshot"]["phase0"][0]["blueprint"]["contracts"]["verification"];
    let contracts = &mut session["blueprint"]["contracts"];
    contracts["verification"] = from.clone();
    contracts["environment"]["packages"] = json!([
        {"ecosystem": "npm", "name": "react", "version_spec": null, "source": "npm",
         "approved_by": "blueprint", "request_id": null, "cwd": "web/admin"},
        {"ecosystem": "npm", "name": "vite", "version_spec": null, "source": "npm",
         "approved_by": "blueprint", "request_id": null}
    ]);
    data["snapshot"]["phase0"][0] = session;
    data
}

#[test]
fn a_design_shows_the_folder_of_each_package_and_check_and_what_is_off() {
    for (locale, off) in [
        (Locale::Ko, "다시 넣기 전까지 제외됨"),
        (Locale::En, "Left out until you put it back"),
    ] {
        for width in WIDTHS {
            let mut r = page(&parts(locale), width);
            let count = format!("{off} 1 · jest (legacy)");
            let shown = r.draw();
            says(&shown, &[&count], width);
            never(&shown, &["npx vitest run"], width);
            r.key('s');
            r.settle();
            let checks = format!("3 · vitest (web), go (worker), pytest (tools) · {count}");
            let legacy = format!("jest (legacy) · npx jest · {off}");
            let shown = r.draw();
            says(
                &shown,
                &[
                    "react (web/admin), vite",
                    &checks,
                    "vitest (web) · npx vitest run",
                    "go (worker) · go test ./...",
                    &legacy,
                ],
                width,
            );
            never(&shown, &["full_test:"], width);
            assert!(r.none_sent());
        }
    }
}

/// Two checks of one folder are one folder, whatever took them out.
#[test]
fn what_is_counted_while_folded_are_the_folders() {
    for (locale, three_of_four, one_of_two) in [
        (
            Locale::Ko,
            "빠진 검사가 있는 폴더 3개",
            "빠진 검사가 있는 폴더 1개",
        ),
        (
            Locale::En,
            "Folders with a check left out: 3",
            "Folders with a check left out: 1",
        ),
    ] {
        for width in WIDTHS {
            // The plan that waits: a second suite of `worker`, which the person took out.
            let mut list = three();
            let mut more = list[0].clone();
            more["check_id"] = json!("full_test:pytest@worker");
            more["runner"] = json!("pytest");
            more["cwd"] = json!("worker");
            list.as_array_mut().unwrap().push(more);
            let mut data = still("s3_plan_facts", locale);
            let session = scenario("s3_plan_facts")["script"][0]["event"]["session"].take();
            data["snapshot"]["goals"][0]["phase"] = session["phase"].clone();
            data["snapshot"]["phase0"][0] = session;
            data["snapshot"]["phase0"][0]["prepare"]["suites_left_out"] = list;
            says(&page(&data, width).draw(), &[three_of_four], width);

            // The design: both suites of `legacy` are off.
            let mut data = parts(locale);
            let spec = &mut data["snapshot"]["phase0"][0]["blueprint"]["contracts"]["verification"];
            let mut more = spec["checks"][3].clone();
            more["check_id"] = json!("full_test:mocha@legacy");
            more["runner"] = json!("mocha");
            spec["checks"].as_array_mut().unwrap().push(more);
            let mut r = page(&data, width);
            says(&r.draw(), &[one_of_two], width);
            // Open, the checks that run and those that do not are counted apart.
            r.key('s');
            r.settle();
            let two = ["3 · vitest (web)", "2 · jest (legacy), mocha (legacy)"];
            says(&r.draw(), &two, width);
        }
    }
}

/// The list is that of the finish. What landed may be another commit, for more than one reason,
/// so no line gives the checks the commit of the landing or says that main has moved on.
#[test]
fn the_checks_stay_those_of_the_finish_when_the_goal_lands() {
    const LANDED: &str = "77aa001";
    for (locale, count) in [
        (Locale::Ko, "빠진 검사가 있는 폴더 2개"),
        (Locale::En, "Folders with a check left out: 2"),
    ] {
        for width in WIDTHS {
            let mut data = still("s5_requirements", locale);
            // Before: the names stand under the title of the finish.
            let mut r = page(&data, width);
            r.key('2');
            r.settle();
            let under = format!("{} {count}", T::Finish.text(locale));
            says(&r.draw(), &[&under], width);

            // After, with a commit of its own.
            let briefing = &mut data["queries"]["briefing"];
            assert_ne!(briefing["proof"]["sha"], LANDED);
            briefing["landing"] = json!({"target": "branch", "state": "landed",
                "ref": "orch/G3", "sha_short": LANDED, "at": 1_765_400_050.0});
            data["snapshot"]["goals"][0]["phase"] = json!("landed");
            let shown = page(&data, width).draw();
            let (checks, own) = shown.split_once(T::MyRepo.text(locale)).unwrap();
            assert!(own.contains(LANDED), "{width}\n{shown}");
            assert!(!checks.contains(LANDED), "{width}\n{shown}");
            says(checks, &["worker · go", "legacy · jest"], width);
            says(checks, &[T::Finish.text(locale)], width);
        }
    }
}

/// The contract refuses control characters in a folder, but not those that turn the text around
/// or that nobody sees, and a runner may be any text. Both stay on their line, no such character
/// is drawn, and a design, which a person confirms, marks where one is.
#[test]
fn the_names_of_a_folder_and_a_runner_cannot_break_the_page() {
    const FOLDER: &str = "leg\u{202e}acy\u{200b}x";
    const RUNNER: &str = "je\nst\u{1b}[31m";
    let drawn = |shown: &str| {
        let odd = |c: char| {
            c != '\n' && c.is_control()
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}')
        };
        assert!(!shown.contains(odd), "{shown:?}");
    };
    for width in WIDTHS {
        let mut data = parts(Locale::Ko);
        let contracts = &mut data["snapshot"]["phase0"][0]["blueprint"]["contracts"];
        contracts["verification"]["checks"][3]["cwd"] = json!(FOLDER);
        contracts["verification"]["checks"][3]["runner"] = json!(RUNNER);
        contracts["environment"]["packages"][0]["cwd"] = json!(FOLDER);
        let mut r = page(&data, width);
        let shown = r.draw();
        drawn(&shown);
        let name = r"je ⏎ st\u{1b}[31m (leg\u{202e}acy\u{200b}x)";
        says(&shown, &[&format!("제외됨 1 · {name}")], width);
        r.key('s');
        r.settle();
        let shown = r.draw();
        drawn(&shown);
        let command = format!("{name} · npx jest");
        let package = r"react (leg\u{202e}acy\u{200b}x), vite";
        says(&shown, &[package, &command], width);

        let mut data = still("s5_requirements", Locale::Ko);
        let mut list = three();
        list[0]["cwd"] = json!(FOLDER);
        list[0]["runner"] = json!(RUNNER);
        data["queries"]["briefing"]["suites_left_out"] = list;
        let mut r = page(&data, width);
        let shown = r.draw();
        drawn(&shown);
        says(&shown, &["[작업자] legacyx · je st · 다시"], width);
        r.key('2');
        r.settle();
        let shown = r.draw();
        drawn(&shown);
        says(&shown, &["[작업자] legacyx · jest[31m"], width);
    }
}

/// Two folders whose names look the same are two folders, also before the details are open.
#[test]
fn a_folder_with_an_unseen_character_does_not_read_as_another_one() {
    for locale in [Locale::Ko, Locale::En] {
        for width in WIDTHS {
            let mut data = parts(locale);
            let contracts = &mut data["snapshot"]["phase0"][0]["blueprint"]["contracts"];
            let checks = &mut contracts["verification"]["checks"];
            for (n, folder) in [(1, "web"), (2, "web\u{200b}")] {
                checks[n]["runner"] = json!("vitest");
                checks[n]["cwd"] = json!(folder);
            }
            let shown = page(&data, width).draw();
            says(&shown, &[r"vitest (web), vitest (web\u{200b})"], width);
        }
    }
}

/// A suite that ran in the version before and that the person took out since: the check is the
/// same, and only the list of those that run is shorter.
#[test]
fn a_suite_taken_out_since_the_version_before_is_a_change_that_is_not_folded() {
    for (locale, off) in [
        (Locale::Ko, "다시 넣기 전까지 제외됨"),
        (Locale::En, "Left out until you put it back"),
    ] {
        for width in WIDTHS {
            let from = parts(locale);
            let from = &from["snapshot"]["phase0"][0]["blueprint"]["contracts"]["verification"];
            let mut data = scenario("s1_stale_confirm");
            data["snapshot"]["modes"]["locale"] = json!(locale);
            for version in 0..2 {
                let session = &mut data["script"][version]["event"]["session"];
                let spec = &mut session["blueprint"]["contracts"]["verification"];
                *spec = from.clone();
                if version == 0 {
                    let legacy = spec["checks"][3]["check_id"].clone();
                    spec["full_test"].as_array_mut().unwrap().push(legacy);
                }
            }
            let mut r = Rig::start(&data, 7.0, OPERATE);
            r.size = (width, 90);
            r.settle();
            never(&r.draw(), &[off, "●"], width);
            r.advance(20.0);
            r.until_shown("v2");
            r.settle();
            let checks = format!(
                "● {} 3 · vitest (web), go (worker), pytest (tools) · {off} 1 · jest (legacy)",
                T::Checks.text(locale)
            );
            let shown = r.draw();
            says(&shown, &["v1 → v2 · 1", &checks], width);
            never(&shown, &["npx jest"], width);
        }
    }
}

/// A past summary is a briefing too.
#[test]
fn a_past_summary_names_them_as_well() {
    for (locale, reasons) in REASONS {
        for width in WIDTHS {
            let mut data = scenario("brief_away");
            data["snapshot"]["modes"]["locale"] = json!(locale);
            data["queries"]["briefing"]["suites_left_out"] = three();
            let mut r = Rig::home_at(&data, 1.0, OPERATE);
            r.size = (width, 90);
            r.key('b');
            r.until_shown(T::SummaryAway.text(locale));
            r.settle();
            r.enter();
            r.until_shown(T::Results.text(locale));
            says(&r.draw(), &reasons, width);
        }
    }
}

/// Enter confirms the page as it is, folded too. Nothing is taken out here, the person chose the
/// packages, and there is no version before, so no other rule keeps these rows in view.
#[test]
fn every_folder_of_a_design_is_in_view_before_it_can_be_confirmed() {
    for locale in [Locale::Ko, Locale::En] {
        for width in WIDTHS {
            let mut data = still("s1_web", locale);
            let mut session = scenario("s1_web")["script"][0]["event"]["session"].take();
            let blueprint = &mut session["blueprint"];
            let from = parts(locale);
            let from = &from["snapshot"]["phase0"][0]["blueprint"]["contracts"]["environment"];
            blueprint["contracts"]["environment"]["packages"] = from["packages"].clone();
            blueprint["field_origins"]["contracts.environment.packages"] = json!("human");
            // A check that is no full test, and that neither list names.
            let spec = &mut blueprint["contracts"]["verification"];
            let mut more = spec["checks"][1].clone();
            more["check_id"] = json!("acceptance");
            more["scope"] = json!("acceptance");
            more["cwd"] = json!("e2e");
            spec["checks"].as_array_mut().unwrap().push(more);
            data["snapshot"]["phase0"][0] = session;
            let mut r = page(&data, width);
            let shown = r.draw();
            let checks = format!(
                "{} 3 · vitest (web), pytest (api), pytest (e2e)",
                T::Checks.text(locale)
            );
            let packages = format!("{} react (web/admin), vite", T::Packages.text(locale));
            says(&shown, &[&checks, &packages], width);
            never(&shown, &["npx vitest run"], width);
            r.enter();
            r.until("the word to the engine", |r| !r.sent().is_empty());
            assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
        }
    }
}

/// Ten folders with long names, one of them longer than a line of the smallest window.
fn many() -> Vec<String> {
    let long = |i: usize| format!("services/payments-gateway-europe-{i}/worker");
    let longest = "one-folder-whose-name-is-longer-than-a-line-of-the-smallest-window";
    (0..9).map(long).chain([longest.into()]).collect()
}

/// A full test in each of `many`, and a package in a folder of its own.
fn fill(session: &mut Value) {
    let contracts = &mut session["blueprint"]["contracts"];
    let web = scenario("s1_web")["script"][0]["event"]["session"]["blueprint"].take();
    let one = &web["contracts"]["verification"]["checks"][0];
    let (mut checks, mut ids) = (Vec::new(), Vec::new());
    for folder in many() {
        let mut check = one.clone();
        let id = format!("full_test:vitest@{folder}");
        check["check_id"] = json!(id);
        check["cwd"] = json!(folder);
        checks.push(check);
        ids.push(id);
    }
    let spec = &mut contracts["verification"];
    spec["checks"] = json!(checks);
    spec["m1_checks"] = json!(ids);
    spec["full_test"] = json!(ids);
    contracts["environment"]["packages"] = json!([{"ecosystem": "npm", "name": "react",
        "version_spec": null, "source": "npm", "approved_by": "blueprint",
        "request_id": null, "cwd": "web/admin"}]);
}

/// The design as it opens on a window of this size. A higher one would have shown it already.
fn opened(data: &Value, seconds: f64, size: (u16, u16)) -> Rig {
    let mut r = Rig::opening(data, seconds, OPERATE, false);
    r.size = size;
    r.until("a connection", |r| r.screen.connected());
    r.settle();
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r
}

/// Press Enter until it confirms. Returns the page at each press.
fn enter_until_sent(r: &mut Rig) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        assert!(seen.len() < 20, "never sent:\n{}", r.draw());
        assert!(r.none_sent(), "{}", r.draw());
        seen.push(joined(&r.draw()));
        r.enter();
        if r.screen.notice() != Some(T::RowUnread) {
            break;
        }
        r.settle();
    }
    r.until("the word to the engine", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
    seen
}

/// As on the row of a change that is hard to undo, Enter shows the next part until all of it was
/// on the screen, and then it confirms.
#[test]
fn on_a_low_window_enter_shows_every_folder_before_it_confirms() {
    for locale in [Locale::Ko, Locale::En] {
        for size in [(48, 15), (80, 15), (100, 15), (160, 15), (48, 24)] {
            let mut data = still("s1_web", locale);
            let mut session = scenario("s1_web")["script"][0]["event"]["session"].take();
            fill(&mut session);
            data["snapshot"]["phase0"][0] = session;
            let mut r = opened(&data, 0.0, size);
            let seen = enter_until_sent(&mut r);
            assert!(seen.len() > 1 || size.0 > 100, "{size:?}\n{seen:#?}");
            for folder in many().iter().map(String::as_str).chain(["web/admin"]) {
                assert!(
                    seen.iter().any(|shown| shown.contains(folder)),
                    "{size:?} {folder}\n{seen:#?}"
                );
            }
        }
    }
}

#[test]
fn another_width_or_another_version_of_the_design_is_read_again() {
    const LOW: (u16, u16) = (48, 15);
    let mut data = scenario("s1_stale_confirm");
    for version in 0..2 {
        fill(&mut data["script"][version]["event"]["session"]);
    }
    let open = |size| opened(&data, 7.0, size);
    let mut r = open((160, 90));
    r.size = LOW;
    r.settle();
    r.settle();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowUnread), "{}", r.draw());
    assert!(r.none_sent());

    let presses = enter_until_sent(&mut open(LOW)).len();
    assert!(presses > 1);
    let mut r = open(LOW);
    for _ in 1..presses {
        r.enter();
        r.settle();
    }
    assert!(r.none_sent());
    r.advance(20.0);
    r.until_shown("v2");
    r.settle();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowUnread), "{}", r.draw());
    assert!(r.none_sent());
    enter_until_sent(&mut r);
}

/// Nothing of this is asked of a design at the top.
#[test]
fn a_design_at_the_top_is_folded_and_confirmed_as_before() {
    for locale in [Locale::Ko, Locale::En] {
        for size in [(48, 15), (48, 90), (80, 90), (100, 90), (160, 90)] {
            let mut data = still("s1_web", locale);
            let mut session = scenario("s1_web")["script"][0]["event"]["session"].take();
            for check in session["blueprint"]["contracts"]["verification"]["checks"]
                .as_array_mut()
                .unwrap()
            {
                check.as_object_mut().unwrap().remove("cwd");
            }
            data["snapshot"]["phase0"][0] = session;
            let mut r = opened(&data, 0.0, size);
            let checks = format!("{} 2 ·", T::Checks.text(locale));
            never(&r.draw(), &[&checks], size.0);
            r.enter();
            r.until("the word to the engine", |r| !r.sent().is_empty());
            assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
        }
    }
}
