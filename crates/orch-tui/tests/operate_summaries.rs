//! What happened without the person: the banners of the home, the past summaries behind `b`, and
//! the word to the engine that one was read (DESIGN.md §26.6).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

/// The banner, which stands below the badges and the line that says who works.
fn banner_row(shown: &str) -> &str {
    let closes = [Locale::Ko, Locale::En].map(|l| T::BannerClose.text(l));
    let mut rows = shown.lines();
    rows.find(|l| l.trim_end().ends_with("· b") || closes.iter().any(|c| l.contains(c)))
        .unwrap_or_default()
}

/// A summary behind the banner of `brief_away`.
fn opened(r: &mut Rig) {
    r.key('b');
    r.until_shown(ko(T::SummaryAway));
    assert!(r.draw().contains(ko(T::SummaryUnread)));
    r.settle();
    r.enter();
    r.until_shown(ko(T::Results));
}

#[test]
fn reading_a_summary_tells_the_engine_once_and_its_banner_goes() {
    let mut r = Rig::home_at(&scenario("brief_away"), 1.0, OPERATE);
    let shown = r.draw();
    assert!(banner_row(&shown).trim_end().ends_with("· b"), "{shown}");
    opened(&mut r);
    assert!(r.sent().is_empty(), "it was not on the screen long enough");
    r.settle();
    r.until("the word to the engine", |r| !r.sent().is_empty());
    r.settle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].params, P::BriefingMarkRead { briefing_id } if briefing_id == "B8"));
    assert_eq!(sent[0].target.as_ref().unwrap().id, "B8");
    assert_eq!(sent[0].item_id, None, "no row of the home is about it");
    r.press(KeyCode::Esc);
    r.until_shown(ko(T::SummaryAway));
    r.press(KeyCode::Esc);
    r.refresh();
    let shown = r.draw();
    assert!(!banner_row(&shown).contains("· b"), "{shown}");
    assert_eq!(r.screen.open_goal(), None);
}

#[test]
fn a_screen_without_rights_says_so_instead_of_a_failed_reading() {
    let mut r = Rig::home_at(&scenario("brief_away"), 1.0, READ_ONLY);
    r.key('b');
    r.until_shown(ko(T::NoRights));
    assert!(!r.draw().contains(ko(T::SummariesFailed)));
    assert!(r.none_sent());
}

#[test]
fn the_unread_row_of_a_summary_is_named_in_the_request() {
    let mut data = scenario("brief_away");
    let mut row = scenario("home_running")["snapshot"]["todo"]["fyi"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "briefing_unread")
        .unwrap()
        .clone();
    row["target"]["id"] = json!("B8");
    row["item_id"] = json!("briefing_unread:B8");
    let mut read = row["actions"][0].clone();
    read["query"] = Value::Null;
    read["action"] = json!("briefing_mark_read");
    read["key"] = json!("x");
    row["actions"].as_array_mut().unwrap().push(read);
    data["script"] = json!([]);
    data["snapshot"]["todo"]["fyi"] = json!([row]);
    data["snapshot"]["todo"]["decide_now"] = json!([]);
    let mut r = Rig::home(&data);
    // Enter on that row of the home opens the summary itself.
    r.enter();
    r.until_shown(ko(T::Results));
    r.settle();
    r.until("the word to the engine", |r| !r.sent().is_empty());
    let sent = r.sent();
    assert_eq!(sent[0].item_id.as_deref(), Some("briefing_unread:B8"));
    assert_eq!(sent[0].expect.item_version, row["version"].as_i64());
}

#[test]
fn one_leads_to_the_most_urgent_row_and_sends_nothing_for_it() {
    let mut data = scenario("brief_away");
    // The oldest one is not the most urgent one.
    let rows = data["snapshot"]["todo"]["decide_now"]
        .as_array_mut()
        .unwrap();
    let mut urgent = rows[0].clone();
    rows[0]["level"] = json!("info");
    urgent["item_id"] = json!("unhold:C00033");
    urgent["target"]["id"] = json!("C00033");
    urgent["level"] = json!("high");
    urgent["created_at"] = json!(1765399999.0);
    rows.push(urgent);
    let mut r = Rig::home_at(&data, 1.0, OPERATE);
    r.key('2');
    opened(&mut r);
    assert!(r.draw().contains(ko(T::SummaryUrgent)));
    r.key('1');
    let shown = r.draw();
    assert!(shown.contains("1/") && shown.contains("C00033"), "{shown}");
    r.settle();
    assert!(r.kinds().iter().all(|k| k.as_str() == "briefing_mark_read"));
}

#[test]
fn a_failed_reading_says_so_and_r_asks_again() {
    let mut data = scenario("brief_away");
    data["queries"] = json!({});
    let mut r = Rig::home_at(&data, 1.0, OPERATE);
    r.key('b');
    r.until_shown(ko(T::SummariesFailed));
    r.settle();
    r.key('r');
    r.until_shown(ko(T::SummariesFailed));
    r.press(KeyCode::Esc);
    assert!(!r.draw().contains(ko(T::SummariesFailed)));
    assert!(r.none_sent());
}

#[test]
fn x_closes_the_recovery_banner_and_nothing_else() {
    let mut r = Rig::home(&scenario("recovery_restart"));
    let shown = r.draw();
    let banner = banner_row(&shown);
    // Two goals and the cards of both.
    assert!(banner.contains("G3") && banner.contains("1개") && banner.contains("12"));
    assert!(banner.contains(ko(T::BannerClose)), "{shown}");
    r.key('x');
    let shown = r.draw();
    assert!(!shown.contains(ko(T::BannerClose)), "{shown}");
    assert_eq!(r.screen.notice(), None);
    assert!(r.none_sent());
    // The same recovery stays closed while its cards go on, but another start is news.
    r.advance(2.0);
    r.refresh();
    assert!(!r.draw().contains(ko(T::BannerClose)));
    let mut state = r.mock.lock().unwrap().state().clone();
    state.run_id = "run-9".into();
    r.screen.home_mut().refresh(Some(&state));
    assert!(r.draw().contains(ko(T::BannerClose)));
}

#[test]
fn a_goal_that_the_lost_screen_stopped_says_where_it_goes_on() {
    let mut data = scenario("recovery_lease_lost");
    for (locale, own) in [("ko", Locale::Ko), ("en", Locale::En)] {
        data["snapshot"]["modes"]["locale"] = json!(locale);
        let mut r = Rig::home(&data);
        let shown = r.draw();
        let text = T::BannerInterrupted.text(own);
        let start = text.split('{').next().unwrap();
        assert!(banner_row(&shown).contains(start), "{shown}");
        assert!(banner_row(&shown).contains(" g"), "{shown}");
    }
}

#[test]
fn a_narrow_home_keeps_the_key_of_the_banner_and_the_selected_row() {
    let mut r = Rig::home(&scenario("recovery_restart"));
    r.size = (48, 15);
    let shown = r.draw();
    assert!(
        banner_row(&shown).trim_end().ends_with(ko(T::BannerClose)),
        "{shown}"
    );
    assert!(shown.contains("C00015"), "{shown}");
}
