use super::protocol::{Request, Response};
use super::server::{handle, permitted, serve_as};
use super::{call, render, run_command, ClientError};
use crate::artifacts::gate::tests::{capture_with, secret_result};
use crate::artifacts::tests::verdict_for;
use crate::artifacts::{Artifact, ArtifactState, Decision};
use crate::result_store::ResultStore;
use crate::task::{Task, TaskId, TaskManager, TaskStatus};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn artifact_in(state: Option<Decision>, body: &str) -> Artifact {
    let mut artifact = Artifact::patch(
        format!("diff --git a/{body} b/{body}\n").into_bytes(),
        json!({"base_ref": "abc", "result_tree": "def"}),
    );
    if let Some(decision) = state {
        let mut verdict = verdict_for(&artifact, decision);
        verdict.reasons = vec!["probe secrets: github_token at src/a.rs:3".to_string()];
        artifact.apply(verdict).unwrap();
    }
    artifact
}

fn task(id: &str, artifact: Option<Artifact>) -> Task {
    let now = chrono::Utc::now();
    let artifacts = artifact.into_iter().collect();
    Task {
        id: TaskId(id.to_string()),
        description: format!("description of {id}"),
        repo_path: "/repos/r".into(),
        branch: "HEAD".into(),
        model: "m".into(),
        status: TaskStatus::Completed {
            finished_at: now,
            result: secret_result(Some(capture_with(artifacts))),
        },
        created_at: now,
        last_updated_at: now,
        ttl_ms: None,
        not_before: None,
        identity_hint: None,
        origin: None,
        lineage: None,
    }
}

async fn manager(dir: &Path) -> Arc<TaskManager> {
    let store = ResultStore::open(dir, Duration::from_secs(86400)).unwrap();
    for task in [
        task("q1", Some(artifact_in(None, "q"))),
        task("e1", Some(artifact_in(Some(Decision::Escalated), "e"))),
        task("e2", Some(artifact_in(Some(Decision::Escalated), "f"))),
        task("r1", Some(artifact_in(Some(Decision::Released), "r"))),
        task("bare", None),
    ] {
        store.persist(&task).unwrap();
    }
    let manager = Arc::new(TaskManager::new(0));
    manager.attach_result_store(Arc::new(store)).await;
    manager
}

fn id(text: &str) -> TaskId {
    TaskId(text.to_string())
}

fn release(task_id: &str, reason: Option<&str>) -> Request {
    Request::Approve {
        task_id: task_id.to_string(),
        reason: reason.map(str::to_string),
    }
}

fn reject(task_id: &str, reason: Option<&str>) -> Request {
    Request::Deny {
        task_id: task_id.to_string(),
        reason: reason.map(str::to_string),
    }
}

fn show(task_id: &str) -> Request {
    Request::Show {
        task_id: task_id.to_string(),
    }
}

async fn state_of(manager: &TaskManager, task: &str) -> ArtifactState {
    manager.artifact_lookup(&id(task)).await.unwrap().1[0].state()
}

#[tokio::test]
async fn listing_shows_every_artifact_with_its_state_and_filters_by_state() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let all = handle(&manager, Request::List { state: None }).await;
    assert!(all.ok);
    let rows = all.data["artifacts"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    let escalated = handle(
        &manager,
        Request::List {
            state: Some(ArtifactState::Escalated),
        },
    )
    .await;
    let rows = escalated.data["artifacts"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["state"] == "escalated"));
    assert_eq!(
        rows[0]["reasons"][0],
        "probe secrets: github_token at src/a.rs:3"
    );
    let quarantined = handle(
        &manager,
        Request::List {
            state: Some(ArtifactState::Quarantined),
        },
    )
    .await;
    assert_eq!(quarantined.data["artifacts"][0]["task_id"], "q1");
    assert_eq!(quarantined.data["artifacts"][0]["auditor"], Value::Null);
}

#[tokio::test]
async fn an_artifact_waiting_for_model_access_says_so_and_since_when_in_list_and_show() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let none = handle(&manager, Request::List { state: None }).await;
    assert!(none.data["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["waiting_for_model_since"].is_null()));
    manager.mark_waiting_for_model(&id("q1"));
    let since = manager.waiting_for_model_since(&id("q1")).unwrap();
    let listing = handle(&manager, Request::List { state: None }).await;
    let row = listing.data["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["task_id"] == "q1")
        .unwrap();
    assert_eq!(row["waiting_for_model_since"], json!(since));
    let shown = handle(&manager, show("q1")).await;
    assert_eq!(shown.data["waiting_for_model_since"], json!(since));
    let rendered_list = render(&Request::List { state: None }, &listing);
    assert!(
        rendered_list.contains("[waiting for model access since"),
        "{rendered_list}"
    );
    let rendered_show = render(&show("q1"), &shown);
    assert!(
        rendered_show.contains("waiting: for model access since"),
        "{rendered_show}"
    );
    manager.clear_waiting_for_model(&id("q1"));
    let after = handle(&manager, show("q1")).await;
    assert!(!render(&show("q1"), &after).contains("waiting:"));
}

#[tokio::test]
async fn showing_a_task_gives_the_manifest_the_description_and_no_artifact_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let shown = handle(&manager, show("e1")).await;
    assert!(shown.ok);
    assert_eq!(shown.data["manifest"]["state"], "escalated");
    assert_eq!(shown.data["description"], "description of e1");
    assert_eq!(shown.data["overlapping_coverage"], false);
    assert!(!shown.data.to_string().contains("diff --git"));
    assert!(!handle(&manager, show("nope")).await.ok);
    let bare = handle(&manager, show("bare")).await;
    assert_eq!(bare.error.as_deref(), Some("the task holds no artifact"));
    let quarantined = handle(&manager, show("q1")).await;
    assert_eq!(quarantined.data["manifest"]["verdict"], Value::Null);
}

#[tokio::test]
async fn only_a_human_release_moves_an_escalated_artifact_to_released_and_it_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let early = handle(&manager, release("q1", Some("too early"))).await;
    assert!(!early.ok);
    assert!(early.error.unwrap().contains("only an escalated artifact"));
    assert_eq!(state_of(&manager, "q1").await, ArtifactState::Quarantined);

    let released = handle(&manager, release("e1", Some("looked at every hunk"))).await;
    assert!(released.ok, "{released:?}");
    assert_eq!(released.data["state"], "released");
    assert_eq!(released.data["auditor"], "human");
    let (_, artifacts) = manager.artifact_lookup(&id("e1")).await.unwrap();
    let verdict = artifacts[0].verdict().unwrap();
    assert_eq!(verdict.auditor.identity, "human");
    assert_eq!(verdict.reasons, ["looked at every hunk"]);
    assert_eq!(
        artifacts[0].prior_verdict().unwrap().decision,
        Decision::Escalated
    );
    assert!(artifacts[0].released_bytes().is_ok());

    let shown = handle(&manager, show("e1")).await;
    assert_eq!(shown.data["prior_verdict"]["decision"], "escalated");
    let again = handle(&manager, release("e1", None)).await;
    assert!(!again.ok);
    assert!(again.error.unwrap().contains("final"));

    let restarted = {
        let again = Arc::new(TaskManager::new(0));
        let store = ResultStore::open(dir.path(), Duration::from_secs(86400)).unwrap();
        again.attach_result_store(Arc::new(store)).await;
        again
    };
    assert_eq!(state_of(&restarted, "e1").await, ArtifactState::Released);
    let (_, artifacts) = restarted.artifact_lookup(&id("e1")).await.unwrap();
    assert_eq!(artifacts[0].verdict().unwrap().auditor.identity, "human");
}

#[tokio::test]
async fn a_human_reject_works_from_quarantine_and_escalation_and_defaults_its_reasons() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let rejected = handle(&manager, reject("q1", None)).await;
    assert!(rejected.ok);
    assert_eq!(state_of(&manager, "q1").await, ArtifactState::Rejected);
    let (_, artifacts) = manager.artifact_lookup(&id("q1")).await.unwrap();
    assert_eq!(
        artifacts[0].verdict().unwrap().reasons,
        ["rejected by a human"]
    );
    assert!(handle(&manager, reject("e2", Some("   "))).await.ok);
    assert_eq!(state_of(&manager, "e2").await, ArtifactState::Rejected);
    let released_first = handle(&manager, release("e1", None)).await;
    assert!(released_first.ok);
    let (_, artifacts) = manager.artifact_lookup(&id("e1")).await.unwrap();
    assert_eq!(
        artifacts[0].verdict().unwrap().reasons,
        ["released by a human"]
    );
    assert!(!handle(&manager, reject("r1", None)).await.ok);
    assert_eq!(state_of(&manager, "r1").await, ArtifactState::Released);
}

#[tokio::test]
async fn invalid_reasons_and_unknown_tasks_are_refused_without_changing_state() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    for reason in ["multi\nline".to_string(), "x".repeat(500)] {
        let refused = handle(&manager, release("e1", Some(&reason))).await;
        assert!(!refused.ok);
        assert!(refused.error.unwrap().contains("reasons"));
    }
    assert_eq!(state_of(&manager, "e1").await, ArtifactState::Escalated);
    for request in [
        release("ghost", None),
        reject("ghost", None),
        release("bare", None),
    ] {
        let refused = handle(&manager, request).await;
        assert!(!refused.ok);
    }
}

async fn serving(
    manager: Arc<TaskManager>,
    own_uid: u32,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("admin").join("artifacts.sock");
    let path = socket.clone();
    let handle = tokio::spawn(async move {
        let _ = serve_as(manager, &path, own_uid).await;
    });
    for _ in 0..200 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (dir, socket, handle)
}

fn own_uid() -> u32 {
    unsafe { libc::geteuid() }
}

#[tokio::test]
async fn the_socket_is_private_and_the_cli_round_trip_releases_an_escalated_artifact() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let (_guard, socket, server) = serving(Arc::clone(&manager), own_uid()).await;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&socket), 0o600);
    assert_eq!(mode(socket.parent().unwrap()), 0o700);

    let listing = run_command(&socket, Request::List { state: None })
        .await
        .unwrap();
    assert!(listing.contains("e1  escalated"), "{listing}");
    assert!(listing.contains("probe secrets: github_token"), "{listing}");
    let shown = run_command(&socket, show("e1")).await.unwrap();
    assert!(shown.contains("state: escalated"), "{shown}");
    assert!(
        shown.contains("verdict: escalated by artifact-auditor"),
        "{shown}"
    );
    let released = run_command(&socket, release("e1", Some("ok")))
        .await
        .unwrap();
    assert!(released.starts_with("released e1 by human"), "{released}");
    assert_eq!(state_of(&manager, "e1").await, ArtifactState::Released);
    let shown = run_command(&socket, show("e1")).await.unwrap();
    assert!(shown.contains("verdict: released by human"), "{shown}");
    assert!(
        shown.contains("overrode: escalated by artifact-auditor"),
        "{shown}"
    );
    let refused = run_command(&socket, release("q1", None)).await.unwrap_err();
    assert!(matches!(refused, ClientError::Refused(_)));
    assert!(refused.to_string().contains("only an escalated"));
    let none = run_command(
        &socket,
        Request::List {
            state: Some(ArtifactState::Rejected),
        },
    )
    .await
    .unwrap();
    assert_eq!(none, "no artifacts\n");
    server.abort();
}

#[tokio::test]
async fn a_peer_running_as_another_user_gets_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let (_guard, socket, server) = serving(Arc::clone(&manager), own_uid() + 1).await;
    let outcome = call(&socket, &Request::List { state: None }).await;
    assert!(
        matches!(outcome, Err(ClientError::Exchange(_))),
        "{outcome:?}"
    );
    let released = call(&socket, &release("e1", None)).await;
    assert!(released.is_err());
    assert_eq!(state_of(&manager, "e1").await, ArtifactState::Escalated);
    assert!(permitted(5, 5));
    assert!(!permitted(5, 6));
    server.abort();
}

#[tokio::test]
async fn garbage_oversized_and_unknown_requests_get_a_failure_not_a_decision() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let (_guard, socket, server) = serving(Arc::clone(&manager), own_uid()).await;
    let exchange = |payload: Vec<u8>| {
        let socket = socket.clone();
        async move {
            let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let _ = stream.write_all(&payload).await;
            let mut reply = String::new();
            let _ = stream.read_to_string(&mut reply).await;
            serde_json::from_str::<Response>(reply.trim()).ok()
        }
    };
    let binary = exchange(vec![0xff, 0xfe, b'\n']).await.unwrap();
    assert!(!binary.ok);
    assert!(binary.error.unwrap().starts_with("could not read"));
    let garbage = exchange(b"not json\n".to_vec()).await.unwrap();
    assert!(!garbage.ok);
    assert!(garbage.error.unwrap().starts_with("bad request"));
    let unknown = exchange(b"{\"op\":\"force_release\",\"task_id\":\"e1\"}\n".to_vec())
        .await
        .unwrap();
    assert!(!unknown.ok);
    let mut huge = vec![b'x'; super::MAX_LINE_BYTES + 10];
    huge.push(b'\n');
    if let Some(oversized) = exchange(huge).await {
        assert_eq!(oversized.error.as_deref(), Some("the request is too large"));
    }
    assert_eq!(state_of(&manager, "e1").await, ArtifactState::Escalated);
    server.abort();
}

#[tokio::test(start_paused = true)]
async fn a_client_that_sends_nothing_is_dropped_after_a_timeout() {
    use tokio::io::AsyncReadExt;
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let (_guard, socket, server) = serving(manager, own_uid()).await;
    let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    let parsed: Response = serde_json::from_str(reply.trim()).unwrap();
    assert_eq!(
        parsed.error.as_deref(),
        Some("timed out waiting for a request")
    );
    server.abort();
}

#[tokio::test]
async fn the_authority_prints_without_content() {
    assert_eq!(format!("{:?}", super::test_authority()), "HumanAuthority");
}

#[tokio::test]
async fn the_client_reports_a_missing_socket_and_a_server_that_hangs_up() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("none.sock");
    let error = call(&missing, &Request::List { state: None })
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Connect { .. }));
    assert!(error.to_string().contains("none.sock"));
    let silent = dir.path().join("silent.sock");
    let listener = crate::mcp::listen::bind_private(&silent).await.unwrap();
    tokio::spawn(async move {
        loop {
            if let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        }
    });
    let error = call(&silent, &Request::List { state: None })
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Exchange(_)));
    let refusal = ClientError::Refused("no".into());
    assert_eq!(refusal.to_string(), "no");
}

#[test]
fn rendering_covers_a_quarantined_artifact_a_failed_response_and_sparse_data() {
    let quarantined = Response::success(json!({
        "task_id": "q1", "description": "d",
        "manifest": {"state": "quarantined", "status": "stored", "size": 3, "sha256": "ab", "meta": {}, "verdict": null},
    }));
    let text = render(&show("q1"), &quarantined);
    assert!(text.contains("verdict: none (still quarantined)"), "{text}");
    assert!(text.contains("base_ref: -"), "{text}");
    let empty = render(
        &Request::List { state: None },
        &Response::success(json!({})),
    );
    assert_eq!(empty, "no artifacts\n");
    let sparse = Response::success(json!({
        "task_id": "t", "description": "d",
        "manifest": {"state": "escalated", "status": "stored", "size": 3, "sha256": "ab", "meta": {},
            "verdict": {"decision": "escalated", "auditor": {"identity": "a", "probe_version": "1"}, "reasons": ["r1"],
                "audit": {"wall_ms": 5, "model": "m", "chunks": 2, "tokens": {"prompt": 1, "completion": 2}, "escalation_reason": "x",
                    "probes": [{"probe": "ci", "outcome": "flag", "findings": 1}],
                    "findings": [{"probe": "ci", "code": "ci_file", "path": "p", "line": null}]},
                "coverage": {"ranges": [{"start": 0, "end": 3}], "size": 3, "chunk_errors": 0}}},
        "overlapping_coverage": false, "prior_verdict": null,
    }));
    let text = render(&show("t"), &sparse);
    for expected in [
        "reason: r1",
        "audit: 5 ms, model m, 2 chunks",
        "probe ci flag (1)",
        "finding ci ci_file p:-",
        "coverage: 1 ranges over 3 bytes",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    let human = Response::success(
        json!({"state": "rejected", "task_id": "t", "auditor": "human", "sha256": "0123456789abcdef"}),
    );
    assert_eq!(
        render(&reject("t", None), &human),
        "rejected t by human (sha256 0123456789ab)\n"
    );
}

#[tokio::test]
async fn no_mcp_tool_or_registry_tool_can_release_reject_or_even_name_the_admin_path() {
    use crate::artifacts::review::tests::Fake;
    use crate::mcp::jsonrpc::JsonRpcRequest;
    use crate::mcp::NannaMcpServer;
    let dir = tempfile::tempdir().unwrap();
    let manager = manager(dir.path()).await;
    let server = NannaMcpServer::new(
        Arc::clone(&manager),
        Arc::new(Fake::releasing(0)),
        crate::auditor::test_support::fixture_gate(),
        10,
    );
    let rpc = |method: &str, params: Value| JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(json!(1)),
        method: method.to_string(),
        params: Some(params),
    };
    let listed = server
        .handle_request(rpc("tools/list", json!({})))
        .await
        .result
        .unwrap()
        .to_string()
        .to_lowercase();
    for forbidden in [
        "release_artifact",
        "reject_artifact",
        "human",
        "admin",
        "apply_verdict",
        "verdict",
    ] {
        assert!(!listed.contains(forbidden), "{forbidden}");
    }
    let forced = [
        ("release_artifact", json!({"task_id": "e1"})),
        ("reject_artifact", json!({"task_id": "e1"})),
        (
            "apply_verdict",
            json!({"task_id": "e1", "decision": "released"}),
        ),
        (
            "get_artifact",
            json!({"task_id": "e1", "artifact_id": "patch", "decision": "released", "state": "released", "auditor": "human"}),
        ),
        ("get_task_result", json!({"task_id": "e1", "release": true})),
        (
            "get_task_changes",
            json!({"task_id": "e1", "approve": true}),
        ),
    ];
    for (name, arguments) in forced {
        let _ = server
            .handle_request(rpc(
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            ))
            .await;
        assert_eq!(
            state_of(&manager, "e1").await,
            ArtifactState::Escalated,
            "{name}"
        );
        assert_eq!(
            state_of(&manager, "q1").await,
            ArtifactState::Quarantined,
            "{name}"
        );
    }

    let workspace = tempfile::tempdir().unwrap();
    let registry = crate::tools::create_tool_registry(workspace.path());
    for name in registry.list_tools() {
        let lowered = name.to_lowercase();
        for forbidden in ["release", "reject", "human", "admin", "verdict", "artifact"] {
            assert!(!lowered.contains(forbidden), "{name}");
        }
    }
    for name in ["release_artifact", "artifact_admin", "apply_verdict"] {
        assert!(
            registry
                .execute(name, json!({"task_id": "e1"}))
                .await
                .is_err(),
            "{name}"
        );
    }
}
