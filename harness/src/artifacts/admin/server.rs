use super::protocol::{Request, Response, MAX_LINE_BYTES};
use super::HumanAuthority;
use crate::artifacts::{bounded, ArtifactState, Decision, PATCH_ID};
use crate::mcp::listen::{bind_private, ListenError};
use crate::task::{TaskId, TaskManager};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const ACCEPT_BACKOFF: Duration = Duration::from_millis(200);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const DESCRIPTION_CHARS: usize = 500;
const DEFAULT_RELEASE_REASON: &str = "released by a human";
const DEFAULT_REJECT_REASON: &str = "rejected by a human";

fn state_name(state: ArtifactState) -> Value {
    serde_json::to_value(state).unwrap_or(Value::Null)
}

fn row(listing: &crate::task::ArtifactListing) -> Value {
    let artifact = &listing.artifact;
    let verdict = artifact.verdict();
    json!({
        "task_id": listing.task_id.0,
        "artifact_id": artifact.id(),
        "state": state_name(artifact.state()),
        "status": serde_json::to_value(artifact.status()).unwrap_or(Value::Null),
        "size": artifact.size(),
        "sha256": artifact.sha256(),
        "created_at": listing.created_at,
        "waiting_for_model_since": listing.waiting_since,
        "auditor": verdict.map(|v| v.auditor.identity.clone()),
        "reasons": verdict.map(|v| v.reasons.clone()).unwrap_or_default(),
        "escalation_reason": verdict
            .and_then(|v| v.audit.as_ref())
            .and_then(|audit| audit.escalation_reason.clone()),
    })
}

async fn show(manager: &TaskManager, task_id: &str) -> Response {
    let id = TaskId(task_id.to_string());
    let Some((_, artifacts)) = manager.artifact_lookup(&id).await else {
        return Response::failure("no such task");
    };
    let Some(artifact) = artifacts.iter().find(|a| a.id() == PATCH_ID) else {
        return Response::failure("the task holds no artifact");
    };
    let description = manager
        .audit_job_info(&id)
        .await
        .map(|info| bounded(&info.description, DESCRIPTION_CHARS))
        .unwrap_or_default();
    Response::success(json!({
        "task_id": task_id,
        "description": description,
        "manifest": artifact.manifest(manager.artifact_expiry(&id)),
        "prior_verdict": artifact.prior_verdict(),
        "waiting_for_model_since": manager.waiting_for_model_since(&id),
        "overlapping_coverage": artifact
            .verdict()
            .and_then(|v| v.coverage.as_ref())
            .is_some_and(|c| c.has_overlaps()),
    }))
}

async fn decide(
    manager: &TaskManager,
    task_id: &str,
    decision: Decision,
    reason: Option<&str>,
) -> Response {
    let authority = HumanAuthority(());
    let fallback = match decision {
        Decision::Released => DEFAULT_RELEASE_REASON,
        _ => DEFAULT_REJECT_REASON,
    };
    let reason = reason.filter(|r| !r.trim().is_empty()).unwrap_or(fallback);
    let id = TaskId(task_id.to_string());
    match manager
        .apply_human_decision(&authority, &id, PATCH_ID, decision, reason)
        .await
    {
        Ok((artifact, verdict)) => Response::success(json!({
            "task_id": task_id,
            "state": state_name(artifact.state()),
            "sha256": verdict.sha256,
            "auditor": verdict.auditor.identity,
        })),
        Err(error) => Response::failure(error.to_string()),
    }
}

pub async fn handle(manager: &TaskManager, request: Request) -> Response {
    match request {
        Request::List { state } => {
            let rows: Vec<Value> = manager
                .artifact_overview()
                .await
                .iter()
                .filter(|listing| state.is_none_or(|wanted| listing.artifact.state() == wanted))
                .map(row)
                .collect();
            Response::success(json!({ "artifacts": rows }))
        }
        Request::Show { task_id } => show(manager, &task_id).await,
        Request::Approve { task_id, reason } => {
            decide(manager, &task_id, Decision::Released, reason.as_deref()).await
        }
        Request::Deny { task_id, reason } => {
            decide(manager, &task_id, Decision::Rejected, reason.as_deref()).await
        }
    }
}

async fn read_request(stream: &mut UnixStream) -> Result<Request, String> {
    let mut reader = BufReader::new(stream.take(MAX_LINE_BYTES as u64 + 1));
    let mut line = String::new();
    match tokio::time::timeout(READ_TIMEOUT, reader.read_line(&mut line)).await {
        Err(_) => return Err("timed out waiting for a request".to_string()),
        Ok(Err(error)) => return Err(format!("could not read the request: {error}")),
        Ok(Ok(_)) => {}
    }
    if line.len() > MAX_LINE_BYTES {
        return Err("the request is too large".to_string());
    }
    serde_json::from_str(line.trim()).map_err(|error| format!("bad request: {error}"))
}

pub(super) fn permitted(peer_uid: u32, own_uid: u32) -> bool {
    peer_uid == own_uid
}

async fn serve_connection(mut stream: UnixStream, manager: Arc<TaskManager>, own_uid: u32) {
    let allowed = stream
        .peer_cred()
        .map(|cred| permitted(cred.uid(), own_uid))
        .unwrap_or(false);
    if !allowed {
        tracing::warn!("refused an artifact admin connection from another user");
        return;
    }
    let response = match read_request(&mut stream).await {
        Ok(request) => handle(&manager, request).await,
        Err(message) => Response::failure(message),
    };
    let mut line = serde_json::to_string(&response).unwrap_or_default();
    line.push('\n');
    let _ = stream.write_all(line.as_bytes()).await;
    let _ = stream.shutdown().await;
}

pub async fn serve(manager: Arc<TaskManager>, path: &Path) -> Result<(), ListenError> {
    serve_as(manager, path, unsafe { libc::geteuid() }).await
}

pub(super) async fn serve_as(
    manager: Arc<TaskManager>,
    path: &Path,
    own_uid: u32,
) -> Result<(), ListenError> {
    let listener = bind_private(path).await?;
    tracing::info!(socket = %path.display(), "Listening for artifact admin commands");
    loop {
        let accepted = listener
            .accept()
            .await
            .inspect_err(|error| tracing::warn!(%error, "artifact admin accept failed"));
        let pause = if accepted.is_err() {
            ACCEPT_BACKOFF
        } else {
            Duration::ZERO
        };
        if let Ok((stream, _)) = accepted {
            tokio::spawn(serve_connection(stream, Arc::clone(&manager), own_uid));
        }
        tokio::time::sleep(pause).await;
    }
}
