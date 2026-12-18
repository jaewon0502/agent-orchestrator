//! Bind a personal skill decision to the content the user reviewed (§24.4, §27.5).
use super::{EngineLink, LinkError, decisions};
use orch_client::EngineClient;
use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, PersonalSkill, SkillState, TargetRef, TodoItem,
    ids::{Kind, parse_id},
};
use serde_json::json;
use std::collections::{HashMap, HashSet};

fn selectable(skill: &PersonalSkill) -> bool {
    matches!(skill.state, SkillState::Pending | SkillState::Changed)
}

// Both queries describe one catalog. Validate each against its own contents.
pub(super) fn valid_catalog(skills: &[PersonalSkill]) -> bool {
    let mut seen = HashSet::new();
    skills.iter().all(|s| {
        parse_id(&s.skill_id, Some(Kind::Skill)).is_ok_and(|(_, n)| seen.insert(n))
            && s.size_bytes >= 0
            && s.sha256.len() == 64
            && s.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

impl<C: EngineClient> EngineLink<C> {
    /// Read metadata only. The engine owns scanning and hashing the user's files.
    pub fn skills(&mut self) -> Result<Vec<PersonalSkill>, LinkError> {
        let reply = self.query("skills", &json!({}))?;
        if let Ok(skills) = serde_json::from_value::<Vec<PersonalSkill>>(reply)
            && valid_catalog(&skills)
        {
            return Ok(skills);
        }
        self.disconnect();
        Err(LinkError::Protocol)
    }

    /// The optional FYI row and the settings list share one explicit submission path.
    pub fn confirm_skills(
        &mut self,
        request_id: String,
        row: Option<&TodoItem>,
        selected: &[PersonalSkill],
    ) -> Result<ActionResponse, LinkError> {
        if !selected.iter().all(selectable) {
            return Err(LinkError::InvalidAction);
        }
        let (skill_ids, sha256s) = selected
            .iter()
            .map(|s| (s.skill_id.clone(), s.sha256.clone()))
            .unzip();
        let params = ActionParams::SkillsConfirm { skill_ids, sha256s };
        if let Some(shown) = row {
            self.check_displayed(shown)?;
            return self.act(&decisions::request(request_id, shown, params));
        }
        // Settings can open the same list while its FYI reminder is still present.
        let board = &self.snapshot().ok_or(LinkError::Offline)?.todo;
        let mut rows = board.fyi.iter().filter(|item| {
            item.target.is_none()
                && item
                    .actions
                    .iter()
                    .any(|a| a.action == Some(params.action()))
        });
        let Some(item) = rows.next() else {
            return self.snapshot_action(request_id, params);
        };
        if rows.next().is_some() {
            return Err(LinkError::InvalidAction);
        }
        self.act(&decisions::request(request_id, item, params))
    }

    pub fn set_skill_excluded(
        &mut self,
        request_id: String,
        skill_id: &str,
        excluded: bool,
    ) -> Result<ActionResponse, LinkError> {
        let target = TargetRef::new(Kind::Skill, skill_id).map_err(|_| LinkError::InvalidAction)?;
        self.act_on(
            request_id,
            target,
            ActionParams::SkillSetExcluded {
                skill_id: skill_id.into(),
                excluded,
            },
            None,
        )
    }

    /// Re-read on both typed and raw requests, keeping the original hashes and order.
    /// The engine can still return Stale if the file changes after this check.
    pub(super) fn check_skills(&mut self, request: &ActionRequest) -> Result<(), LinkError> {
        let invalid = LinkError::InvalidAction;
        if request.expect.blueprint.is_some() || request.expect.merge_id.is_some() {
            return Err(invalid);
        }
        match &request.params {
            ActionParams::SkillsConfirm { skill_ids, sha256s } => {
                if skill_ids.is_empty() || skill_ids.len() != sha256s.len() {
                    return Err(invalid);
                }
                let mut available: HashMap<_, _> = self
                    .skills()?
                    .into_iter()
                    .filter(selectable)
                    .map(|s| (s.skill_id, s.sha256))
                    .collect();
                // Removal prevents a duplicate id from consuming the same entry twice.
                for (id, hash) in skill_ids.iter().zip(sha256s) {
                    let current = available.remove(id).ok_or(invalid)?;
                    if current != *hash {
                        return Err(LinkError::StaleSkills);
                    }
                }
            }
            ActionParams::SkillSetExcluded { skill_id, .. } => {
                if !self.skills()?.iter().any(|s| s.skill_id == *skill_id) {
                    return Err(invalid);
                }
            }
            _ => return Err(invalid),
        }
        Ok(())
    }
}
