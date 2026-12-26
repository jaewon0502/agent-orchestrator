//! A proof over HTTP (DESIGN.md §27.8 rule 9): the product's own server is started on a free
//! port of this machine, asked what the design expects, and ended with all it started.

use std::io::{Read, Seek};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use orch_contract::{CommandSpec, HttpProbe, ProofStep};
use serde_json::Value;

use super::{
    CliExecution, MAX_CLI_CAPTURE_BYTES, MAX_CLI_TIMEOUT_S, PROBES_MAX, Round, command, end,
};
use crate::loopback::{Answer, ask, free_port, valid_route};
use crate::manager::local::child_exited;

/// How long one request may take; the first ones wait for the server to listen.
const REQUEST: Duration = Duration::from_secs(10);
const PAUSE: Duration = Duration::from_millis(50);

/// The request a step is named after: the first that was not answered as expected, else the
/// first one.
#[derive(Clone, Debug)]
pub(super) struct Asked {
    pub method: String,
    pub route: String,
    /// `None` without an answer.
    pub status: Option<i64>,
}

fn valid(probe: &HttpProbe) -> bool {
    matches!(probe.method.as_str(), "GET" | "HEAD") && valid_route(&probe.path)
}

fn expected(probe: &HttpProbe, answer: &Answer) -> bool {
    let body = String::from_utf8_lossy(&answer.body);
    let keys = || -> Option<Value> { serde_json::from_slice(&answer.body).ok() };
    answer.status == probe.expect_status
        && probe
            .body_contains
            .as_ref()
            .is_none_or(|text| body.contains(text.as_str()))
        && (probe.json_keys.is_empty()
            || keys().is_some_and(|v| probe.json_keys.iter().all(|k| v.get(k).is_some())))
}

pub(super) fn run(
    round: &Round,
    step: &ProofStep,
    start: &CommandSpec,
    stopped: &dyn Fn() -> bool,
) -> CliExecution {
    let probes = &step.expect.http;
    let first = probes.first().map(|p| Asked {
        method: p.method.clone(),
        route: p.path.clone(),
        status: None,
    });
    let failed = |why: String| CliExecution {
        exit_code: -1,
        stderr: why,
        http: first.clone(),
        ..CliExecution::default()
    };
    if probes.is_empty() || probes.len() > PROBES_MAX || !probes.iter().all(valid) {
        return failed("invalid HTTP requests".to_owned());
    }
    let mut proc = match command(round, start) {
        Ok(proc) => proc,
        Err(why) => return failed(why),
    };
    let log = || {
        let file = tempfile::tempfile()?;
        Ok::<_, std::io::Error>((file.try_clone()?, file.try_clone()?, file))
    };
    let (port, (out, err, mut log)) = match free_port().and_then(|port| Ok((port, log()?))) {
        Ok(found) => found,
        Err(e) => return failed(format!("no port or file for the server: {e}")),
    };
    let spawned = proc
        .env("PORT", port.to_string())
        .env("HOST", "127.0.0.1")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn();
    let mut server = match spawned {
        Ok(server) => server,
        Err(e) => return failed(format!("spawn failed: {e}")),
    };

    let limit = Duration::from_secs(start.timeout_s.clamp(1, MAX_CLI_TIMEOUT_S));
    let deadline = Instant::now() + limit;
    let ready = step.route.as_deref().filter(|r| valid_route(r));
    let ready = ready.unwrap_or(&probes[0].path);
    let answers = loop {
        if stopped() || Instant::now() >= deadline {
            break false;
        }
        if ask(port, "GET", ready, deadline.min(Instant::now() + REQUEST)).is_ok() {
            break true;
        }
        // Not reaped here: `end` signals its group, which it may have left behind.
        if !matches!(child_exited(server.id()), Ok(false)) {
            break false;
        }
        thread::sleep(PAUSE);
    };

    let mut transcript = String::new();
    let mut wrong = None;
    for probe in probes.iter().take_while(|_| answers) {
        if stopped() {
            break;
        }
        let answer = ask(
            port,
            &probe.method,
            &probe.path,
            deadline.min(Instant::now() + REQUEST),
        );
        let status = answer.as_ref().ok().map(|a| a.status);
        let line = status.map_or("no answer".to_owned(), |s| s.to_string());
        transcript.push_str(&format!("{} {} -> {line}\n", probe.method, probe.path));
        let as_expected = answer.is_ok_and(|a| {
            let shown = &a.body[..a.body.len().min(MAX_CLI_CAPTURE_BYTES / PROBES_MAX)];
            transcript.push_str(&String::from_utf8_lossy(shown));
            if !shown.is_empty() && !shown.ends_with(b"\n") {
                transcript.push('\n');
            }
            expected(probe, &a)
        });
        if !as_expected && wrong.is_none() {
            wrong = Some(Asked {
                method: probe.method.clone(),
                route: probe.path.clone(),
                status,
            });
        }
    }
    let passed = answers && wrong.is_none() && !stopped();
    end(&mut server);

    let mut said = Vec::new();
    if !passed && log.rewind().is_ok() {
        let _ = log
            .take(MAX_CLI_CAPTURE_BYTES as u64)
            .read_to_end(&mut said);
    }
    let asked = if passed {
        first.map(|a| Asked {
            status: Some(probes[0].expect_status),
            ..a
        })
    } else {
        wrong.or(first)
    };
    CliExecution {
        exit_code: 0,
        stdout: transcript,
        stderr: String::from_utf8_lossy(&said).into_owned(),
        timed_out: !answers && Instant::now() >= deadline,
        passed,
        http: asked,
    }
}

#[cfg(test)]
mod tests {
    use orch_contract::{
        MessageKey, Milestone, MockBoundary, PlaybookKind, ProofArtifact, ProofExpect, ProofKind,
        ProofPath, Scalar,
    };

    use super::super::{CliProofRunRequest, execute_cli_proofs};
    use super::*;
    use crate::stacks::Tools;

    fn probe(status: i64, body: Option<&str>, keys: &[&str]) -> HttpProbe {
        HttpProbe {
            method: "GET".to_owned(),
            path: "/".to_owned(),
            expect_status: status,
            body_contains: body.map(str::to_owned),
            json_keys: keys.iter().map(|k| (*k).to_owned()).collect(),
        }
    }

    /// A server that passes on what an outside service says, and one page that is missing.
    const SERVER: &str = r#"
import http.server, os, sys, urllib.request
class App(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/sky":
            body = urllib.request.urlopen(os.environ["WEATHER_URL"] + "/v1/today").read()
            code = 200
        else:
            body, code = b"nothing here", 404
        self.send_response(code)
        self.end_headers()
        self.wfile.write(body)
print("listening", flush=True)
http.server.HTTPServer((os.environ["HOST"], int(os.environ["PORT"])), App).serve_forever()
"#;

    #[test]
    fn a_server_is_started_asked_and_ended() {
        let Some(python) = Tools::from_env().find("python3") else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let work_dir = tmp.path().join("work");
        std::fs::create_dir_all(work_dir.join("tests/weather/v1")).unwrap();
        std::fs::write(work_dir.join("app.py"), SERVER).unwrap();
        let sky = work_dir.join("tests/weather/v1/today.json");
        std::fs::write(sky, r#"{"sky":"clear"}"#).unwrap();
        let step = |id: &str, script: &str, http| ProofStep {
            proof_id: id.to_owned(),
            kind: ProofKind::HttpCheck,
            path: ProofPath::Success,
            area: None,
            command: Some(CommandSpec {
                argv: vec![python.display().to_string(), script.to_owned()],
                cwd: ".".to_owned(),
                env: Vec::new(),
                timeout_s: 60,
                display: "python app.py".to_owned(),
            }),
            route: None,
            ui: Vec::new(),
            stdin: None,
            transitions: Vec::new(),
            expect: ProofExpect {
                http,
                dom: Vec::new(),
                exit_code: None,
                stdout_contains: Vec::new(),
                metric_check: None,
                limits: None,
            },
            required: true,
        };
        let at = |path: &str, probe: HttpProbe| HttpProbe {
            path: path.to_owned(),
            ..probe
        };
        let steps = [
            step(
                "works",
                "app.py",
                vec![
                    at("/sky", probe(200, Some("clear"), &["sky"])),
                    at("/none", probe(404, None, &[])),
                ],
            ),
            step(
                "wrong",
                "app.py",
                vec![
                    at("/sky", probe(200, None, &[])),
                    at("/none", probe(200, None, &[])),
                ],
            ),
            step(
                "missing",
                "other.py",
                vec![at("/sky", probe(200, None, &[]))],
            ),
        ];
        let bundle = execute_cli_proofs(
            &CliProofRunRequest {
                bundle_id: "pb-http",
                goal_id: "G1",
                card_id: None,
                milestone: Milestone::M1,
                sha: "5d21c8a",
                playbook: PlaybookKind::Feature,
                state_root: &tmp.path().join("state"),
                work_dir: &work_dir,
                steps: &steps,
                setup: &[],
                mocks: &[MockBoundary {
                    name: "weather".to_owned(),
                    base_url_env: "WEATHER_URL".to_owned(),
                    fixture_dir: "tests/weather".to_owned(),
                }],
                scores: &[],
                now: 500.0,
            },
            &|| false,
            &|_, _| {},
        )
        .unwrap();
        let [works, wrong, missing] = &bundle.artifacts[..] else {
            panic!("three artifacts")
        };
        let said = |a: &ProofArtifact| a.excerpt.as_ref().unwrap().text.clone();
        assert_eq!(works.status, "pass", "{}", said(works));
        assert_eq!(works.kind, ProofKind::HttpCheck);
        assert_eq!(works.title.key, MessageKey::ProofTitleHttpCheck);
        assert_eq!(works.title.args["status"], Scalar::Int(200));
        assert_eq!(works.title.text_args["route"].text, "/sky");
        assert!(said(works).contains("GET /sky -> 200\n{\"sky\":\"clear\"}"));
        assert!(said(works).contains("GET /none -> 404"));

        // Named after the request that failed, with what the server said.
        assert_eq!(wrong.status, "fail");
        assert_eq!(wrong.title.text_args["route"].text, "/none");
        assert_eq!(wrong.title.args["status"], Scalar::Int(404));

        assert_eq!(missing.status, "fail");
        assert_eq!(missing.title.key, MessageKey::ProofTitleHttpNoResponse);
        assert!(said(missing).contains("other.py"), "{}", said(missing));
    }

    #[test]
    fn an_answer_is_expected_by_status_text_and_keys() {
        let answer = Answer {
            status: 200,
            body: br#"{"items":[]}"#.to_vec(),
        };
        assert!(expected(&probe(200, None, &[]), &answer));
        assert!(expected(&probe(200, Some("items"), &["items"]), &answer));
        assert!(!expected(&probe(201, None, &[]), &answer));
        assert!(!expected(&probe(200, Some("total"), &[]), &answer));
        assert!(!expected(&probe(200, None, &["total"]), &answer));
        assert!(!valid(&HttpProbe {
            method: "POST".to_owned(),
            ..probe(200, None, &[])
        }));
    }
}
