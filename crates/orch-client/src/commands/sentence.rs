//! Noninteractive input for a registered project. A sentence creates an
//! unconfirmed draft. It is never a command, confirmation or path.
use super::{endpoint_exists, human_socket, invalid};
use crate::{ClientError, EngineClient, SocketAccess, SocketClient, intent, same_major};
use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionResult, ActionStatus, ApprovalMode,
    CONTRACT_VERSION, Expect, FailureDiagnosis, FolderInfo, FolderKind, Snapshot, TargetRef,
    TodoItem, TodoKind, ids::Kind,
};
use serde::de::DeserializeOwned;
use std::{
    hash::{BuildHasher, RandomState},
    path::Path,
};

/// Why [`submit_goal`] names no goal.
#[derive(Debug)]
pub enum GoalError {
    /// Nothing was sent.
    NotSent(ClientError),
    /// Nothing was sent: the text is empty, too long or has control characters.
    Text,
    /// The manager did not take it, with the code of its reason.
    Refused(String),
    /// It was sent, and no answer tells what became of it.
    Unclear(ClientError),
}

impl From<ClientError> for GoalError {
    fn from(error: ClientError) -> Self {
        Self::NotSent(error)
    }
}

fn request(repo: &str, text: &str, view: &Snapshot) -> Result<ActionRequest, GoalError> {
    // The line ends of a file from elsewhere.
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if text.trim().is_empty()
        || text.len() > 64 * 1024
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(GoalError::Text);
    }
    let params = ActionParams::Phase0Start {
        text,
        attachments: Vec::new(),
        folder_choice: "here".into(),
        // This process exits before it can display a review countdown.
        approval_mode: Some(ApprovalMode::ReviewImportant),
    };
    let id = RandomState::new().hash_one(());
    Ok(ActionRequest {
        request_id: format!("sentence-{}-{id:016x}", std::process::id()),
        action: params.action(),
        params,
        item_id: None,
        target: Some(TargetRef::new(Kind::Repo, repo).map_err(|_| invalid())?),
        expect: Expect {
            snapshot_seq: Some(view.seq),
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    })
}

fn accepted(id: &str, result: ActionResponse) -> Result<String, GoalError> {
    let invalid = || GoalError::Unclear(invalid());
    if matches!(result.status, ActionStatus::Rejected | ActionStatus::Stale)
        && result.request_id == id
    {
        let code = result.error.map_or_else(|| "unknown".into(), |e| e.code);
        return Err(GoalError::Refused(code));
    }
    if !matches!(result.status, ActionStatus::Accepted | ActionStatus::Done)
        || result.request_id != id
        || result.error.is_some()
        || result.challenge.is_some()
    {
        return Err(invalid());
    }
    let Some(ActionResult::Goal { goal_id }) = result.result else {
        return Err(invalid());
    };
    let target = TargetRef::new(Kind::Goal, &goal_id).map_err(|_| invalid())?;
    if !result.effects.is_empty() && result.effects != [target] {
        return Err(invalid());
    }
    Ok(goal_id)
}

fn connect(root: &Path) -> Result<SocketClient, ClientError> {
    if !endpoint_exists(root)? {
        return Err(ClientError::Offline("manager unavailable".into()));
    }
    let mut client = SocketClient::new(human_socket(root));
    client.hello()?;
    Ok(client)
}

/// The answer to one read-only query (DESIGN §§19.3, 27.5).
///
/// # Errors
/// The manager is absent, does not show this to the caller or has no such thing.
pub fn query<T: DeserializeOwned>(
    root: &Path,
    name: &str,
    args: &serde_json::Value,
) -> Result<T, ClientError> {
    let answer = connect(root)?.query(name, args)?;
    serde_json::from_value(answer).map_err(|_| invalid())
}

fn look(root: &Path) -> Result<(SocketClient, Snapshot), ClientError> {
    let mut client = connect(root)?;
    let view = client.query("snapshot", &serde_json::json!({}))?;
    Ok((client, serde_json::from_value(view).map_err(|_| invalid())?))
}

/// What a resume lifts, each with the row that tells of it: a full stop or a pause first, then the
/// stop for a repository that changed outside orch, whose row says what changed. Nothing is sent:
/// the person sees each one first (DESIGN §7.1, §18.1).
///
/// # Errors
/// The manager does not answer, or its answer is no snapshot.
pub fn standing(root: &Path) -> Result<Vec<(ActionParams, TodoItem)>, ClientError> {
    let (_, view) = look(root)?;
    let resume = |scope: &str, target| ActionParams::Resume {
        scope: scope.into(),
        target,
    };
    let mut found = Vec::new();
    for row in view.todo.decide_now {
        if matches!(row.kind, TodoKind::ResumeAll | TodoKind::ResumePause) {
            found.insert(0, (resume("all", None), row));
        } else if row.repo_changes.is_some()
            && let Some(repo) = row.target.as_ref().map(|t| t.id.clone())
        {
            found.push((resume("repo", Some(repo)), row));
        }
    }
    Ok(found)
}

/// What lifts the hold of `id`, a card or a lineage: a retry on the route the manager recommends,
/// else on the first it offers, with the row it answers. `None` when nothing one could lift this
/// way is held there. Nothing is sent: the person sees the route first (DESIGN §18.1).
///
/// # Errors
/// The manager is absent or its answer cannot be read.
pub fn release(root: &Path, id: &str) -> Result<Option<(ActionParams, TodoItem)>, ClientError> {
    let (mut client, view) = look(root)?;
    let row = intent::held(&view, id);
    let Some((row, card)) = row.and_then(|r| Some((r, r.target.as_ref()?.id.clone()))) else {
        return Ok(None);
    };
    let found: FailureDiagnosis =
        serde_json::from_value(client.query("diagnosis", &serde_json::json!({"card_id": card}))?)
            .map_err(|_| invalid())?;
    if found.card_id != card {
        return Err(invalid());
    }
    let route = found.recommended_route.or(found.routes.into_iter().next());
    Ok(route.map(|route| {
        let params = ActionParams::HoldRetryRoute {
            card_id: card,
            offering_id: route.offering_id,
        };
        (params, row.clone())
    }))
}

/// Submit one sentence without acquiring a screen lease. Never replay a
/// write when the outcome is unknown.
///
/// # Errors
/// The manager is absent, refuses the action or cannot identify the draft.
pub fn submit_goal(root: &Path, repo: &str, text: &str) -> Result<String, GoalError> {
    if !endpoint_exists(root)? {
        return Err(ClientError::Offline("manager unavailable".into()).into());
    }
    let mut client = SocketClient::new(human_socket(root));
    if !same_major(&client.hello()?, CONTRACT_VERSION) {
        return Err(ClientError::Incompatible.into());
    }
    if client.access() != Some(SocketAccess::Operate) {
        return Err(invalid().into());
    }
    // The installation root and the manager's working directory are not the project.
    let cwd = std::env::current_dir().map_err(|_| invalid())?;
    let path = cwd.to_str().ok_or_else(invalid)?;
    let folder: FolderInfo =
        serde_json::from_value(client.query("folder", &serde_json::json!({"path":path}))?)
            .map_err(|_| invalid())?;
    // Empty folders require the interactive screen 0 flow (§27.5).
    if folder.kind != FolderKind::Git {
        return Err(invalid().into());
    }
    let view: Snapshot = serde_json::from_value(client.query("snapshot", &serde_json::json!({}))?)
        .map_err(|_| invalid())?;
    let req = request(repo, text, &view)?;
    accepted(
        &req.request_id,
        client.try_act(&req)?.map_err(GoalError::Unclear)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_is_only_a_draft_for_the_selected_project() {
        let view: Snapshot =
            serde_json::from_value(crate::socket::tests::snapshot()["result"].take()).unwrap();
        assert!(request("R1", " ", &view).is_err());
        assert!(request("G1", "hello", &view).is_err());
        assert!(matches!(
            request("R1", "\x1b[20m", &view),
            Err(GoalError::Text)
        ));
        // A file with the line ends of Windows or an old Mac.
        let lines = request("R1", "a\r\nb\rc", &view).unwrap();
        assert!(
            matches!(&lines.params, ActionParams::Phase0Start { text, .. } if text == "a\nb\nc")
        );
        let a = request("R1", "한글 목표", &view).unwrap();
        assert_eq!(a.expect.snapshot_seq, Some(view.seq));
        assert_eq!(a.target.unwrap(), TargetRef::new(Kind::Repo, "R1").unwrap());
        assert!(matches!(
            a.params,
            ActionParams::Phase0Start {
                approval_mode: Some(ApprovalMode::ReviewImportant),
                ..
            }
        ));
        assert_ne!(
            a.request_id,
            request("R1", "한글 목표", &view).unwrap().request_id
        );
    }
    #[test]
    fn mismatched_replies_cannot_echo_text_or_confirm_another_goal() {
        let mut reply = ActionResponse {
            request_id: "one".into(),
            status: ActionStatus::Done,
            receipt: None,
            error: None,
            challenge: None,
            effects: vec![TargetRef::new(Kind::Goal, "G1").unwrap()],
            result: Some(ActionResult::Goal {
                goal_id: "G1".into(),
            }),
        };
        let target = reply.effects[0].clone();
        for status in [ActionStatus::Accepted, ActionStatus::Done] {
            reply.status = status;
            reply.effects.clear();
            assert_eq!(accepted("one", reply.clone()).unwrap(), "G1");
            reply.effects.push(target.clone());
            assert_eq!(accepted("one", reply.clone()).unwrap(), "G1");
            reply.effects.push(target.clone());
            assert!(accepted("one", reply.clone()).is_err());
            reply.effects.pop();
            reply.effects[0] = TargetRef::new(Kind::Goal, "G2").unwrap();
            assert!(accepted("one", reply.clone()).is_err());
        }
        reply.effects = vec![target];
        for status in [ActionStatus::Rejected, ActionStatus::Stale] {
            reply.status = status;
            assert!(matches!(
                accepted("one", reply.clone()),
                Err(GoalError::Refused(code)) if code == "unknown"
            ));
            let mut why = reply.clone();
            why.error = serde_json::from_value(serde_json::json!(
                {"code": "refused", "message": {"key": "error.refused"}}
            ))
            .unwrap();
            assert!(matches!(
                accepted("one", why.clone()),
                Err(GoalError::Refused(code)) if code == "refused"
            ));
            assert!(matches!(accepted("two", why), Err(GoalError::Unclear(_))));
        }
        reply.status = ActionStatus::Done;
        assert!(accepted("two", reply.clone()).is_err());
        reply.result = Some(ActionResult::Goal {
            goal_id: "G2".into(),
        });
        assert!(accepted("one", reply.clone()).is_err());
        reply.result = Some(ActionResult::Goal {
            goal_id: "untrusted text".into(),
        });
        assert!(accepted("one", reply).is_err());
    }
}
