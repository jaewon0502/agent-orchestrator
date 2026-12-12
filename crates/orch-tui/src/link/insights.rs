//! Read lesson evidence, comparison outcomes and feature maps (§27.5, §27.10, §27.14).
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{
    ArenaOutcome, FeatureMapRef, LessonCandidate, TextOrigin,
    ids::{Kind, parse_id},
};
use serde_json::json;
use std::collections::HashSet;

fn require_id(id: &str, kind: Kind) -> Result<(), LinkError> {
    parse_id(id, Some(kind))
        .map(|_| ())
        .map_err(|_| LinkError::InvalidAction)
}

fn valid_lesson(item: &LessonCandidate) -> bool {
    matches!(item.state.as_str(), "suggested" | "accepted" | "dismissed")
        && match item.source.as_str() {
            "setup" => item.occurrences == 0,
            // Dismissal resets the recurrence counter without deleting the lesson (§32.1).
            "recurrence" if item.state == "dismissed" => item.occurrences >= 0,
            "recurrence" => item.occurrences >= 2,
            _ => false,
        }
}

fn valid_arena(view: &ArenaOutcome) -> bool {
    let (left, right) = &view.attempt_ids;
    let (Ok(a), Ok(b)) = (
        parse_id(left, Some(Kind::Attempt)),
        parse_id(right, Some(Kind::Attempt)),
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
        && parse_id(&view.card_id, Some(Kind::Card)).is_ok()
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
    !map.area.chars().any(char::is_control)
        && map
            .area
            .split('/')
            .all(|part| !matches!(part.trim(), "" | "." | ".."))
        && map.path == format!(".orch/features/{}.md", map.area)
        && map.sha256.len() == 64
        && map.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        && map
            .updated_by_card
            .as_deref()
            .is_none_or(|id| parse_id(id, Some(Kind::Card)).is_ok())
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
            let mut ids = HashSet::new();
            items
                .iter()
                .all(|item| {
                    valid_lesson(item)
                        && parse_id(&item.lesson_id, Some(Kind::Lesson))
                            .is_ok_and(|id| ids.insert(id))
                })
                .then_some(items)
        })
    }

    pub fn arena(&mut self, goal_id: &str) -> Result<ArenaOutcome, LinkError> {
        require_id(goal_id, Kind::Goal)?;
        let view = self.checked_query("arena", &json!({"goal_id":goal_id}), |value| {
            let view = serde_json::from_value::<ArenaOutcome>(value).ok()?;
            (view.goal_id == goal_id && valid_arena(&view)).then_some(view)
        })?;
        // Historical cards may be absent. A visible card cannot belong to a different goal.
        let snapshot = self.snapshot().ok_or(LinkError::Offline)?;
        let issued = parse_id(&view.card_id, Some(Kind::Card));
        if snapshot.cards.iter().any(|card| {
            card.goal_id != goal_id && parse_id(&card.card_id, Some(Kind::Card)) == issued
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
