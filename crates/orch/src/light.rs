//! The light paths of DESIGN §22.4: `orch status [--json]` and `orch stop`.
//! Both call `orch-client` only. They start no screen, engine or model and
//! leave the terminal mode alone (§29 boundary test 2). They never print text
//! the manager or the store supplied: ids and enum names pass a strict check.

use orch_client::{ClientError, StatusReport, StopOutcome};
use orch_contract::{ActionResponse, ActionStatus, StatusJson};
use std::io::Write;
use std::process::ExitCode;

pub(crate) const USAGE: &str = "orch status [--json]\norch stop";

/// What one light command prints, and its exit code.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) code: u8,
    pub(crate) out: String,
    pub(crate) err: String,
}

impl Reply {
    fn out(code: u8, out: String) -> Self {
        Self {
            code,
            out,
            err: String::new(),
        }
    }

    fn err(code: u8, err: String) -> Self {
        Self {
            code,
            out: String::new(),
            err,
        }
    }

    pub(crate) fn emit(self) -> ExitCode {
        // A reader that left (`orch status | head`) does not change the result.
        let _ = std::io::stdout().write_all(self.out.as_bytes());
        let _ = std::io::stderr().write_all(self.err.as_bytes());
        ExitCode::from(self.code)
    }
}

pub(crate) fn status(json: bool) -> Reply {
    status_reply(
        orch_client::state_root().and_then(|root| orch_client::status(&root)),
        json,
    )
}

pub(crate) fn stop() -> Reply {
    stop_reply(orch_client::state_root().and_then(|root| orch_client::stop(&root)))
}

/// DESIGN §22.4: 0 when the manager answered, 3 when the store was read
/// without it, 4 when there is no installation, 1 when nothing was read.
fn status_reply(report: Result<StatusReport, ClientError>, json: bool) -> Reply {
    let report = match report {
        Ok(report) => report,
        Err(error) => return Reply::err(1, format!("상태를 읽지 못했습니다. {}\n", why(&error))),
    };
    let code = report.exit_code();
    let Some(status) = report.status.as_ref() else {
        return Reply::err(
            code,
            "orch 설치가 없습니다. 먼저 orch 를 실행해 설정을 마치세요.\n".into(),
        );
    };
    if !json {
        return Reply::out(code, summary(status, code == 0));
    }
    match report.to_json() {
        Ok(Some(doc)) => Reply::out(code, doc + "\n"),
        _ => Reply::err(1, "상태를 JSON으로 옮기지 못했습니다.\n".into()),
    }
}

fn stop_reply(outcome: Result<StopOutcome, ClientError>) -> Reply {
    match outcome {
        Ok(StopOutcome::Answered(reply)) => answered(&reply),
        Ok(StopOutcome::Requested) => Reply::err(
            3,
            "관리 프로그램이 답하지 않아 바로 정지하지 못했습니다. 정지 요청 파일을 남겼으니 \
             관리 프로그램이 뜨면 먼저 전체 정지를 합니다. 이미 돌던 작업자는 각자 마감에 끝납니다.\n"
                .into(),
        ),
        Ok(StopOutcome::AlreadyRequested) => Reply::err(
            3,
            "관리 프로그램이 답하지 않아 바로 정지하지 못했습니다. 정지 요청 파일이 이미 있어 \
             그대로 두었습니다. 관리 프로그램이 뜨면 먼저 전체 정지를 합니다.\n"
                .into(),
        ),
        Err(ClientError::Offline(_)) => Reply::err(
            3,
            "관리 프로그램이 답하지 않아 정지하지 못했고, 정지 요청 파일도 남기지 못했습니다.\n"
                .into(),
        ),
        // The caller check refuses a stop from under an agent CLI (§2.1) with
        // the same kind as an unreadable installation.
        Err(ClientError::Protocol(_)) => Reply::err(
            1,
            "정지하지 못했습니다. 에이전트 CLI 아래에서 실행했거나 설치 상태를 읽을 수 없습니다.\n"
                .into(),
        ),
        Err(error) => Reply::err(1, format!("정지하지 못했습니다. {}\n", why(&error))),
    }
}

fn answered(reply: &ActionResponse) -> Reply {
    match reply.status {
        ActionStatus::Done => Reply::out(0, "전체 정지했습니다.\n".into()),
        ActionStatus::Accepted => Reply::out(
            0,
            "전체 정지를 받았습니다. 관리 프로그램이 작업자를 멈추는 중입니다.\n".into(),
        ),
        _ => {
            let code = reply.error.as_ref().map_or("unknown", |e| plain(&e.code));
            Reply::err(
                1,
                format!("관리 프로그램이 정지를 받지 않았습니다({code}).\n"),
            )
        }
    }
}

fn why(error: &ClientError) -> &'static str {
    match error {
        e if e.is_busy() => "관리 프로그램이 바빠 답하지 못했습니다. 잠시 뒤 다시 하세요.",
        ClientError::Offline(_) => "관리 프로그램에 닿지 못했습니다.",
        ClientError::AccessDenied => "관리 프로그램이 이 터미널의 요청을 받지 않았습니다.",
        _ => "관리 프로그램의 답이나 설치 상태를 읽을 수 없습니다.",
    }
}

/// An id or wire name as received, or `?` when it is not plainly one.
fn plain(s: &str) -> &str {
    let ok = (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'));
    if ok { s } else { "?" }
}

/// The human `orch status`: counts, stops, goals and to-do items, one per
/// line, with the contract's wire names.
fn summary(s: &StatusJson, online: bool) -> String {
    let c = &s.counters;
    let mut out = vec![
        format!(
            "관리 프로그램: {}, 엔진 {}",
            if online {
                "응답함"
            } else {
                "응답 없음(저장된 상태를 읽음)"
            },
            s.engine.state.as_str()
        ),
        format!(
            "병합 {}, 진행 {}, 판정 대기 {}, 병합 대기열 {}, 보류 {}, 사람 대기 {}",
            c.merged_today, c.running, c.judging, c.merge_queue, c.held, c.waiting_human
        ),
    ];
    let stops: Vec<String> = s
        .engine
        .stops
        .iter()
        .map(|stop| {
            let targets: Vec<&str> = stop.targets.iter().map(|t| plain(t)).collect();
            if targets.is_empty() {
                plain(&stop.scope).to_owned()
            } else {
                format!("{} {}", plain(&stop.scope), targets.join(" "))
            }
        })
        .collect();
    out.push(format!(
        "정지: {}",
        if stops.is_empty() {
            "없음".to_owned()
        } else {
            stops.join(", ")
        }
    ));
    out.push(format!("목표: {}", s.goals.len()));
    for g in &s.goals {
        out.push(format!(
            "  {} {} 카드 {}/{}, 보류 {}",
            plain(&g.goal_id),
            g.phase.as_str(),
            g.cards_merged,
            g.cards_total,
            g.held
        ));
    }
    out.push(format!("지금 할 일: {}", s.todo.len()));
    for t in &s.todo {
        out.push(format!(
            "  {} {} ({})",
            plain(&t.item_id),
            t.kind.as_str(),
            t.urgency.as_str()
        ));
    }
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{ActionError, CONTRACT_VERSION, MessageRef};
    use serde_json::json;

    fn sample() -> StatusJson {
        serde_json::from_value(json!({
            "contract_version": CONTRACT_VERSION, "at": 2.0,
            "engine": {"state": "running", "run_id": "r", "started_at": 1.0,
                "heartbeat_age_s": 0.0, "lease": "held",
                "stops": [{"scope": "all", "targets": [], "since": 1.0},
                          {"scope": "card", "targets": ["C00001", "\u{1b}[2J"], "since": 1.0}],
                "paused_reason": null},
            "modes": {"run_mode": "foreground", "judge_diversity": "cross_vendor",
                "approval_default": "review_important", "locale": "ko",
                "onboarding_tier": 1, "human_reserve_pct": 20},
            "counters": {"merged_today": 1, "running": 2, "judging": 3, "merge_queue": 4,
                "held": 5, "waiting_human": 6},
            "limits": [],
            "goals": [{"goal_id": "G1", "phase": "running", "playbook": "feature",
                "cards_total": 5, "cards_merged": 1, "held": 3}],
            "todo": [{"item_id": "T1", "kind": "unhold", "urgency": "decide_now",
                "target": {"kind": "C", "id": "C00001"}}]
        }))
        .unwrap()
    }

    fn reply(status: ActionStatus, code: Option<&str>) -> Box<ActionResponse> {
        Box::new(ActionResponse {
            request_id: "0".repeat(32),
            status,
            receipt: None,
            error: code.map(|code| ActionError {
                code: code.into(),
                message: serde_json::from_value::<MessageRef>(
                    json!({"key": "todo.resume_all.title"}),
                )
                .unwrap(),
            }),
            challenge: None,
            effects: Vec::new(),
            result: None,
        })
    }

    #[test]
    fn the_summary_names_counts_stops_goals_and_items_but_never_raw_text() {
        let text = summary(&sample(), true);
        assert_eq!(
            text,
            "관리 프로그램: 응답함, 엔진 running\n\
             병합 1, 진행 2, 판정 대기 3, 병합 대기열 4, 보류 5, 사람 대기 6\n\
             정지: all, card C00001 ?\n\
             목표: 1\n  G1 running 카드 1/5, 보류 3\n\
             지금 할 일: 1\n  T1 unhold (decide_now)\n"
        );
        assert!(
            summary(&sample(), false).starts_with("관리 프로그램: 응답 없음(저장된 상태를 읽음), ")
        );
        let mut empty = sample();
        empty.engine.stops.clear();
        empty.goals.clear();
        empty.todo.clear();
        assert!(summary(&empty, true).contains("정지: 없음\n목표: 0\n지금 할 일: 0\n"));
    }

    #[test]
    fn plain_keeps_ids_and_wire_names_only() {
        for ok in ["G1", "C00001", "decide_now", "a.b:c-d"] {
            assert_eq!(plain(ok), ok);
        }
        for bad in ["", "two words", "\u{1b}[2J", "줄", &"x".repeat(65)] {
            assert_eq!(plain(bad), "?");
        }
    }

    #[test]
    fn an_unread_status_is_exit_one_with_a_fixed_reason() {
        let busy = status_reply(Err(ClientError::Offline("engine busy".into())), true);
        assert_eq!(busy.code, 1);
        assert!(busy.out.is_empty());
        assert!(busy.err.contains("바빠"));
        for error in [
            ClientError::Protocol("secret /path".into()),
            ClientError::ServerInternal,
            ClientError::AccessDenied,
            ClientError::Offline("/private/path".into()),
        ] {
            let r = status_reply(Err(error), false);
            assert_eq!(r.code, 1);
            assert!(!r.err.contains("path"));
        }
    }

    #[test]
    fn stop_answers_map_to_exit_codes_without_echoing_the_manager() {
        let done = stop_reply(Ok(StopOutcome::Answered(reply(ActionStatus::Done, None))));
        assert_eq!((done.code, done.out.as_str()), (0, "전체 정지했습니다.\n"));
        let accepted = stop_reply(Ok(StopOutcome::Answered(reply(
            ActionStatus::Accepted,
            None,
        ))));
        assert_eq!(accepted.code, 0);
        assert!(accepted.out.contains("멈추는 중"));
        for status in [ActionStatus::Rejected, ActionStatus::Stale] {
            let r = stop_reply(Ok(StopOutcome::Answered(reply(status, Some("forbidden")))));
            assert_eq!(r.code, 1);
            assert!(r.out.is_empty() && r.err.contains("(forbidden)"));
        }
        let odd = stop_reply(Ok(StopOutcome::Answered(reply(
            ActionStatus::Rejected,
            Some("\u{1b}]0;title\u{7}"),
        ))));
        assert!(odd.err.contains("(?)") && !odd.err.contains('\u{1b}'));
        let r = stop_reply(Ok(StopOutcome::Answered(reply(ActionStatus::Stale, None))));
        assert!(r.err.contains("(unknown)"));
    }

    #[test]
    fn a_stop_without_an_answer_says_whether_a_request_file_was_left() {
        let left = stop_reply(Ok(StopOutcome::Requested));
        assert_eq!(left.code, 3);
        assert!(left.err.contains("정지 요청 파일을 남겼으니"));
        let kept = stop_reply(Ok(StopOutcome::AlreadyRequested));
        assert_eq!(kept.code, 3);
        assert!(kept.err.contains("이미 있어"));
        let none = stop_reply(Err(ClientError::Offline("cannot persist".into())));
        assert_eq!(none.code, 3);
        assert!(none.err.contains("남기지 못했습니다"));
        let agent = stop_reply(Err(ClientError::Protocol(
            "stop unavailable under an agent CLI".into(),
        )));
        assert_eq!(agent.code, 1);
        assert!(agent.err.contains("에이전트 CLI"));
        let denied = stop_reply(Err(ClientError::AccessDenied));
        assert_eq!(denied.code, 1);
        assert!(denied.err.contains("받지 않았습니다"));
    }
}
