//! Read lesson evidence, comparison outcomes and feature maps (§27.5, §27.10, §27.14).
use super::{EngineLink, LinkError, id_number, require_id, valid_relative_path};
use orch_client::EngineClient;
use orch_contract::{ArenaOutcome, FeatureMapRef, LessonCandidate, TextOrigin, ids::Kind};
use serde_json::json;
use std::collections::HashSet;

// Check structure only. The recurrence threshold for suggesting a lesson is engine policy.
fn valid_lesson(item: &LessonCandidate) -> bool {
    matches!(item.state.as_str(), "suggested" | "accepted" | "dismissed")
        && item.occurrences >= 0
        && match item.source.as_str() {
            "setup" => item.occurrences == 0,
            "recurrence" => true,
            _ => false,
        }
}

// Standalone history and briefings use the same lesson records (§27.10).
pub(super) fn valid_lessons(items: &[LessonCandidate]) -> bool {
    let mut ids = HashSet::new();
    items.iter().all(|item| {
        valid_lesson(item)
            && id_number(&item.lesson_id, Kind::Lesson).is_some_and(|id| ids.insert(id))
    })
}

fn valid_arena(view: &ArenaOutcome) -> bool {
    let (left, right) = &view.attempt_ids;
    let (Some(a), Some(b)) = (
        id_number(left, Kind::Attempt),
        id_number(right, Kind::Attempt),
    ) else {
        return false;
    };
    let (first, second) = &view.bundle_ids;
    // A single passing candidate wins without a comparative judge or scores.
    let rubric_matches_judge = match &view.judge {
        None => view.rubric.is_empty(),
        Some(_) => (3..=6).contains(&view.rubric.len()),
    };
    a != b
        && id_number(&view.card_id, Kind::Card).is_some()
        && first != second
        && [first, second]
            .iter()
            .all(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
        && matches!(
            (view.winner, view.by.as_deref()),
            (None, None) | (Some(0 | 1), Some("judge" | "human"))
        )
        && rubric_matches_judge
        && view.rubric.iter().all(|row| {
            row.criterion.origin == TextOrigin::Model
                && (0..=5).contains(&row.scores.0)
                && (0..=5).contains(&row.scores.1)
        })
        && view
            .graft
            .iter()
            .all(|text| text.origin == TextOrigin::Model)
}

fn valid_map(map: &FeatureMapRef) -> bool {
    valid_relative_path(&map.area)
        && map.path == format!(".orch/features/{}.md", map.area)
        && map.sha256.len() == 64
        && map.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        && map
            .updated_by_card
            .as_deref()
            .is_none_or(|id| id_number(id, Kind::Card).is_some())
}

impl<C: EngineClient> EngineLink<C> {
    pub fn lesson(&mut self, lesson_id: &str) -> Result<LessonCandidate, LinkError> {
        require_id(lesson_id, Kind::Lesson)?;
        self.checked_query("lesson", &json!({"lesson_id":lesson_id}), |value| {
            let item = serde_json::from_value::<LessonCandidate>(value).ok()?;
            (item.lesson_id == lesson_id && valid_lesson(&item)).then_some(item)
        })
    }

    // The list replies do not repeat repo_id. Filtering by repository belongs to the engine.
    pub fn lessons(&mut self, repo_id: Option<&str>) -> Result<Vec<LessonCandidate>, LinkError> {
        let args = if let Some(id) = repo_id {
            require_id(id, Kind::Repo)?;
            json!({"repo_id": id})
        } else {
            json!({})
        };
        self.checked_query("lessons", &args, |value| {
            let items = serde_json::from_value::<Vec<LessonCandidate>>(value).ok()?;
            valid_lessons(&items).then_some(items)
        })
    }

    pub fn arena(&mut self, goal_id: &str) -> Result<ArenaOutcome, LinkError> {
        let goal = require_id(goal_id, Kind::Goal)?;
        let view = self.checked_query("arena", &json!({"goal_id":goal_id}), |value| {
            let view = serde_json::from_value::<ArenaOutcome>(value).ok()?;
            (view.goal_id == goal_id && valid_arena(&view)).then_some(view)
        })?;
        // Historical cards may be absent. A visible card cannot belong to a different goal.
        // Snapshot rows match by number, so an alias cannot hide a conflict.
        let snapshot = self.snapshot().ok_or(LinkError::Offline)?;
        let issued = id_number(&view.card_id, Kind::Card);
        if snapshot.cards.iter().any(|card| {
            id_number(&card.card_id, Kind::Card) == issued
                && id_number(&card.goal_id, Kind::Goal) != Some(goal)
        }) {
            self.disconnect();
            return Err(LinkError::Protocol);
        }
        Ok(view)
    }

    /// Return references and their stale flags. Never open paths supplied by the engine.
    pub fn feature_maps(&mut self, repo_id: &str) -> Result<Vec<FeatureMapRef>, LinkError> {
        require_id(repo_id, Kind::Repo)?;
        self.checked_query("feature_maps", &json!({"repo_id":repo_id}), |value| {
            let maps = serde_json::from_value::<Vec<FeatureMapRef>>(value).ok()?;
            let mut areas = HashSet::new();
            maps.iter()
                .all(|map| valid_map(map) && areas.insert(&map.area))
                .then_some(maps)
        })
    }
}
