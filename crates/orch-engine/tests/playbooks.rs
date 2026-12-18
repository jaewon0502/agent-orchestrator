//! The playbook table (DESIGN.md §27.7, U53): one row per playbook, the roles and defaults of
//! the design table, and every blueprint the Mock scenarios show (the screens' fixtures, which
//! the 2-beta coupling tests compare the engine with) following its row.

use orch_contract::{
    BasePolarity, Blueprint, Check, Milestone, MilestoneRole as R, PlaybookKind as K,
    ProofKind as P,
};
use orch_engine::playbooks::{
    DefaultProofs, MIN_EXPERIMENTS, Surface, TEMPLATES, Template, polarity, template,
};
use std::collections::{BTreeMap, BTreeSet};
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

fn check_red_on_base(t: &Template, red_on_base: &BTreeMap<R, BasePolarity>) -> Result<(), String> {
    for role in red_on_base.keys() {
        if !t.roles.contains(role) {
            return Err(format!("red_on_base {role:?} is not in {:?}", t.kind));
        }
    }
    for role in t.roles {
        let effective = red_on_base
            .get(&role)
            .copied()
            .unwrap_or(BasePolarity::MustFail);
        let want = polarity(role);
        if effective != want {
            return Err(format!(
                "red_on_base {role:?}: got {effective:?}, want {want:?}"
            ));
        }
    }
    Ok(())
}

/// A hillclimb blueprint's M2 stop names a metric check of its verification spec, and its M3
/// cites two required proofs: a `metric` one on that check and a `limit_check` with the limits
/// it checks (§27.7, §27.8). M3 may cite more proofs, required or not, that the spec has.
fn check_hillclimb(bp: &Blueprint) -> Result<(), String> {
    let work = &bp.contracts.work.milestones;
    let spec = &bp.contracts.verification;
    let metric = work
        .iter()
        .find(|m| m.milestone == Milestone::M2)
        .and_then(|m| m.hillclimb.as_ref())
        .map(|stop| stop.metric_check.as_str())
        .ok_or("M2 has no hillclimb stop")?;
    if !spec
        .checks
        .iter()
        .any(|c| matches!(c, Check::MetricCheck(m) if m.check_id == metric))
    {
        return Err(format!("M2 names {metric:?}, which is no metric check"));
    }
    let m3 = work
        .iter()
        .find(|m| m.milestone == Milestone::M3)
        .ok_or("no M3")?;
    let mut cited = Vec::new();
    for id in &m3.proofs {
        let step = spec
            .proofs
            .iter()
            .find(|p| &p.proof_id == id)
            .ok_or(format!("M3 cites {id:?}, which is no proof"))?;
        cited.push(step);
    }
    if !cited.iter().any(|p| {
        p.required && p.kind == P::Metric && p.expect.metric_check.as_deref() == Some(metric)
    }) {
        return Err(format!("M3 cites no required metric proof on {metric:?}"));
    }
    if !cited
        .iter()
        .any(|p| p.required && p.kind == P::LimitCheck && p.expect.limits.is_some())
    {
        return Err("M3 cites no required limit_check proof with its limits".into());
    }
    Ok(())
}

#[test]
fn every_mock_blueprint_follows_its_template() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../orch-mock/scenarios");
    let mut seen = BTreeSet::new();
    let mut checked = 0;
    let mut hillclimbs = 0;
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
            if let Err(err) = check_red_on_base(t, &bp.contracts.verification.red_on_base) {
                panic!("{name}: {err}");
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
            if bp.playbook == K::Hillclimb && bp.confirmed.is_some() {
                if let Err(err) = check_hillclimb(&bp) {
                    panic!("{name}: {err}");
                }
                hillclimbs += 1;
            }
            seen.insert(bp.playbook.as_str());
            checked += 1;
        }
    }
    assert!(checked >= 30, "only {checked} blueprints");
    assert!(
        hillclimbs >= 6,
        "only {hillclimbs} confirmed hillclimb blueprints"
    );
    let all: BTreeSet<&str> = K::ALL.iter().map(|k| k.as_str()).collect();
    assert_eq!(seen, all, "the scenarios show every playbook");
}

#[test]
fn red_on_base_omission_defaults_to_must_fail() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../orch-mock/scenarios/s5_lesson_suggest.json");
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut found = Vec::new();
    blueprints(&raw, &mut found);
    let gardening = found
        .into_iter()
        .find(|bp| bp.playbook == K::Gardening)
        .expect("s5_lesson_suggest has a gardening blueprint");
    let t = template(K::Gardening).unwrap();
    let base = &gardening.contracts.verification.red_on_base;
    assert_eq!(check_red_on_base(t, base), Ok(()));

    // Omitting `lock` defaults to MustFail (§27.8), which contradicts polarity(Lock) == MustPass.
    let mut without_lock = base.clone();
    assert_eq!(without_lock.remove(&R::Lock), Some(BasePolarity::MustPass));
    assert!(check_red_on_base(t, &without_lock).is_err());

    // Omitting roles whose polarity is MustFail still matches the template.
    let mut only_lock = BTreeMap::new();
    only_lock.insert(R::Lock, BasePolarity::MustPass);
    assert_eq!(check_red_on_base(t, &only_lock), Ok(()));

    // Unknown role keys are still rejected.
    let mut extra_role = only_lock;
    extra_role.insert(R::Demo, BasePolarity::MustFail);
    assert!(check_red_on_base(t, &extra_role).is_err());
}

#[test]
fn a_hillclimb_blueprint_needs_its_metric_check_and_its_m3_proofs() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../orch-mock/scenarios/s4_hillclimb_decision.json");
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut found = Vec::new();
    blueprints(&raw, &mut found);
    let bp = found
        .into_iter()
        .find(|bp| bp.playbook == K::Hillclimb)
        .expect("s4_hillclimb_decision has a hillclimb blueprint");
    assert_eq!(check_hillclimb(&bp), Ok(()));

    // Without the metric check M2 names.
    let mut no_check = bp.clone();
    no_check
        .contracts
        .verification
        .checks
        .retain(|c| !matches!(c, Check::MetricCheck(_)));
    assert!(check_hillclimb(&no_check).is_err());

    // With a metric check, but under another name than the one M2 names.
    let mut renamed = bp.clone();
    for c in &mut renamed.contracts.verification.checks {
        if let Check::MetricCheck(m) = c {
            m.check_id = "cv_other".into();
        }
    }
    assert!(check_hillclimb(&renamed).is_err());

    // M3 citing a proof the spec does not have, next to the two it needs.
    let mut ghost = bp.clone();
    ghost.contracts.work.milestones[2]
        .proofs
        .push("confirm_ghost".into());
    assert!(check_hillclimb(&ghost).is_err());

    // Without either proof M3 cites, or with one no longer required.
    for kind in [P::Metric, P::LimitCheck] {
        let mut no_proof = bp.clone();
        let spec = &mut no_proof.contracts.verification;
        let id = spec
            .proofs
            .iter()
            .find(|p| p.kind == kind)
            .unwrap()
            .proof_id
            .clone();
        spec.proofs.retain(|p| p.proof_id != id);
        assert!(check_hillclimb(&no_proof).is_err(), "{kind:?} removed");

        let mut uncited = bp.clone();
        let m3 = &mut uncited.contracts.work.milestones[2];
        assert_eq!(m3.milestone, Milestone::M3);
        m3.proofs.retain(|p| p != &id);
        assert!(check_hillclimb(&uncited).is_err(), "{kind:?} not cited");

        let mut optional = bp.clone();
        for p in &mut optional.contracts.verification.proofs {
            if p.kind == kind {
                p.required = false;
            }
        }
        assert!(check_hillclimb(&optional).is_err(), "{kind:?} optional");
    }

    // A limit_check proof that is still cited and required, but has no limits to check.
    let mut no_limits = bp.clone();
    for p in &mut no_limits.contracts.verification.proofs {
        if p.kind == P::LimitCheck {
            p.expect.limits = None;
        }
    }
    assert!(check_hillclimb(&no_limits).is_err());

    // An optional proof M3 cites next to the two required ones is allowed.
    let mut extra = bp.clone();
    let mut optional = extra
        .contracts
        .verification
        .proofs
        .iter()
        .find(|p| p.kind == P::Metric)
        .unwrap()
        .clone();
    optional.proof_id = "confirm_metric_extra".into();
    optional.required = false;
    extra.contracts.verification.proofs.push(optional);
    extra.contracts.work.milestones[2]
        .proofs
        .push("confirm_metric_extra".into());
    assert_eq!(check_hillclimb(&extra), Ok(()));

    // A metric proof on some other check.
    let mut elsewhere = bp;
    for p in &mut elsewhere.contracts.verification.proofs {
        if p.kind == P::Metric {
            p.expect.metric_check = Some("cv_other".into());
        }
    }
    assert!(check_hillclimb(&elsewhere).is_err());
}
