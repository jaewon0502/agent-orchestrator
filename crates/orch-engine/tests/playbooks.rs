//! The playbook table (DESIGN.md §27.7, U53): one row per playbook, the roles and defaults of
//! the design table, and every blueprint the Mock scenarios show (the screens' fixtures, which
//! the 2-beta coupling tests compare the engine with) following its row.

use orch_contract::{
    BasePolarity, Blueprint, Milestone, MilestoneRole as R, PlaybookKind as K, ProofKind as P,
};
use orch_engine::playbooks::{
    DefaultProofs, MIN_EXPERIMENTS, Surface, TEMPLATES, Template, polarity, template,
};
use std::collections::BTreeSet;
use std::path::Path;

#[test]
fn the_table_has_one_row_per_playbook_in_order() {
    let kinds: Vec<K> = TEMPLATES.iter().map(|t| t.kind).collect();
    assert_eq!(kinds, K::ALL);
    for kind in K::ALL {
        assert_eq!(template(kind).unwrap().kind, kind);
    }
}

#[test]
fn the_rows_are_the_design_table() {
    let row = |kind| *template(kind).unwrap();
    assert_eq!(
        row(K::Feature),
        Template {
            kind: K::Feature,
            roles: [R::Demo, R::Extend, R::AcceptSweep],
            proofs: DefaultProofs::BySurface,
            arena: false,
        }
    );
    assert_eq!(
        row(K::Prototype),
        Template {
            kind: K::Prototype,
            roles: [R::Demo, R::Extend, R::AcceptSweep],
            proofs: DefaultProofs::BySurface,
            arena: true,
        }
    );
    assert_eq!(
        row(K::Bugfix),
        Template {
            kind: K::Bugfix,
            roles: [R::Repro, R::RootFix, R::AcceptSweep],
            proofs: DefaultProofs::BySurface,
            arena: false,
        }
    );
    assert_eq!(
        row(K::Hillclimb),
        Template {
            kind: K::Hillclimb,
            roles: [R::Baseline, R::Experiment, R::Confirm],
            proofs: DefaultProofs::Fixed(&[P::Metric, P::LimitCheck]),
            arena: false,
        }
    );
    assert_eq!(
        row(K::Gardening),
        Template {
            kind: K::Gardening,
            roles: [R::Lock, R::Cleanup, R::AcceptSweep],
            proofs: DefaultProofs::SweepOnly,
            arena: false,
        }
    );
    let bugfix = row(K::Bugfix);
    assert_eq!(bugfix.role(Milestone::M1), Some(R::Repro));
    assert_eq!(bugfix.role(Milestone::M2), Some(R::RootFix));
    assert_eq!(bugfix.role(Milestone::M3), Some(R::AcceptSweep));
    assert_eq!(MIN_EXPERIMENTS, 5);
}

#[test]
fn every_role_is_in_one_template_and_only_lock_tests_must_pass_on_the_base() {
    for role in R::ALL {
        let owners = TEMPLATES.iter().filter(|t| t.roles.contains(&role)).count();
        assert!(owners >= 1, "{role:?} is in no template");
        let want = if role == R::Lock {
            BasePolarity::MustPass
        } else {
            BasePolarity::MustFail
        };
        assert_eq!(polarity(role), want, "{role:?}");
    }
    let lock: Vec<K> = TEMPLATES
        .iter()
        .filter(|t| t.roles.contains(&R::Lock))
        .map(|t| t.kind)
        .collect();
    assert_eq!(lock, [K::Gardening]);
}

#[test]
fn default_proofs_follow_the_surfaces_in_the_table_order() {
    assert_eq!(
        DefaultProofs::BySurface.kinds(&[Surface::Cli, Surface::Web]),
        [P::Screenshot, P::DomCheck, P::StateChart, P::CliTranscript]
    );
    assert_eq!(
        DefaultProofs::BySurface.kinds(&[Surface::Api]),
        [P::HttpCheck]
    );
    assert!(DefaultProofs::BySurface.kinds(&[]).is_empty());
    let hillclimb = template(K::Hillclimb).unwrap().proofs;
    assert_eq!(hillclimb.kinds(&[Surface::Web]), [P::Metric, P::LimitCheck]);
    assert!(DefaultProofs::SweepOnly.kinds(&Surface::ALL).is_empty());
    // Every proof kind is some playbook's default.
    let mut homes: BTreeSet<&str> = BTreeSet::new();
    for t in &TEMPLATES {
        homes.extend(t.proofs.kinds(&Surface::ALL).iter().map(|k| k.as_str()));
    }
    let all: BTreeSet<&str> = P::ALL.iter().map(|k| k.as_str()).collect();
    assert_eq!(homes, all);
}

fn blueprints(value: &serde_json::Value, out: &mut Vec<Blueprint>) {
    match value {
        serde_json::Value::Object(map) => {
            if map.contains_key("contracts") && map.contains_key("playbook") {
                out.push(serde_json::from_value(value.clone()).unwrap());
            }
            map.values().for_each(|v| blueprints(v, out));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| blueprints(v, out)),
        _ => {}
    }
}

#[test]
fn every_mock_blueprint_follows_its_template() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../orch-mock/scenarios");
    let mut seen = BTreeSet::new();
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut found = Vec::new();
        blueprints(&raw, &mut found);
        for bp in found {
            let t = template(bp.playbook).unwrap();
            let work = &bp.contracts.work.milestones;
            let milestones: Vec<Milestone> = work.iter().map(|m| m.milestone).collect();
            assert_eq!(milestones, Milestone::ALL, "{name}: M1, M2, M3");
            let roles: Vec<R> = work.iter().map(|m| m.role).collect();
            assert_eq!(roles, t.roles, "{name}: roles of {:?}", bp.playbook);
            for m in work {
                if let Some(stop) = &m.hillclimb {
                    assert_eq!(stop.min_experiments, MIN_EXPERIMENTS, "{name}");
                }
            }
            for (role, want) in &bp.contracts.verification.red_on_base {
                assert!(t.roles.contains(role), "{name}: red_on_base {role:?}");
                assert_eq!(*want, polarity(*role), "{name}: red_on_base {role:?}");
            }
            assert!(bp.arena.is_none() || t.arena, "{name}: arena");
            let allowed = t.proofs.kinds(&Surface::ALL);
            for step in &bp.contracts.verification.proofs {
                assert!(
                    allowed.contains(&step.kind),
                    "{name}: {:?} proof in a {:?} blueprint",
                    step.kind,
                    bp.playbook
                );
            }
            seen.insert(bp.playbook.as_str());
            checked += 1;
        }
    }
    assert!(checked >= 30, "only {checked} blueprints");
    let all: BTreeSet<&str> = K::ALL.iter().map(|k| k.as_str()).collect();
    assert_eq!(seen, all, "the scenarios show every playbook");
}
