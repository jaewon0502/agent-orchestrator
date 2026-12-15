//! A Mock snapshot follows the reducer's expiry rule even before the first event.

use orch_client::EngineClient;
use orch_mock::{MockEngine, Scenario, scenario_dir, scenario_names};

fn scenario(name: &str) -> Scenario {
    let text = std::fs::read_to_string(scenario_dir().join(format!("{name}.json"))).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn shipped_scenarios_have_no_expired_banner_before_normalization() {
    for name in scenario_names().unwrap() {
        let start = scenario(&name).snapshot;
        for banner in start.banners {
            assert!(
                banner.expires_at.is_none_or(|t| t > start.at),
                "{name}: {} has already expired",
                banner.banner_id
            );
        }
    }
}

#[test]
fn the_first_snapshot_prunes_expired_banners_without_sending_an_event() {
    let mut s = scenario("s5_landing_branch");
    s.script.clear();
    let at = s.snapshot.at;
    let banner = |id: &str, expires_at| {
        let mut b = s.snapshot.banners[0].clone();
        b.banner_id = id.to_owned();
        b.expires_at = expires_at;
        b
    };
    let permanent = banner("permanent", None);
    let future = banner("future", Some(at + 1.0));
    s.snapshot.banners = vec![
        banner("past", Some(at - 1.0)),
        permanent.clone(),
        banner("now", Some(at)),
        future.clone(),
    ];
    let mut mock = MockEngine::new(s).unwrap();
    let start = mock.scenario_start();
    assert_eq!(start.banners, [permanent, future]);
    assert_eq!(mock.state(), &start);
    assert_eq!(mock.snapshot().unwrap(), start);
    assert!(mock.sent().is_empty());
    // Advancing the clock without an event must not change the snapshot at this seq.
    mock.advance(1.0).unwrap();
    assert_eq!(mock.snapshot().unwrap(), start);
    assert!(mock.sent().is_empty());
}
