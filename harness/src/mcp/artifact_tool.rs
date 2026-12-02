use super::handlers;
use crate::artifacts::{Artifact, Blocked};
use crate::changes::base64_encode;
use crate::task::{TaskId, TaskManager};
use chrono::Utc;
use serde_json::{json, Value};

pub(crate) const DEFAULT_PAGE_BYTES: usize = 12 * 1024;
pub(crate) const MAX_PAGE_BYTES: usize = 1024 * 1024;

pub(crate) fn definition() -> Value {
    json!({
        "name": "get_artifact",
        "description": "Download a released artifact of a finished task, byte for byte, as base64 pages. Take artifact_id from the artifacts list of get_task_result. Returns {task_id, artifact_id, offset, length, size, sha256 (of the whole artifact), next_offset (null at the end), data_base64}. Each page is base64, about a third larger on the wire than `limit`: use a limit of 11264 or less when replies are cut at 16 KiB. Check size and sha256 after joining the pages. The `patch` artifact applies with `git apply --index --binary` on meta.base_ref and yields the tree meta.result_tree. Errors: quarantined, escalated, rejected, withheld, too_large, expired, missing.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "The task_id returned by assign_task" },
                "artifact_id": { "type": "string", "description": "Id from the artifacts list of get_task_result, such as `patch`" },
                "offset": { "type": "integer", "minimum": 0, "description": "Byte offset into the artifact (default 0)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_PAGE_BYTES, "description": "Bytes to return before base64 encoding (default 12288, maximum 1048576)" }
            },
            "required": ["task_id", "artifact_id"]
        }
    })
}

pub(crate) fn explain(blocked: Blocked) -> &'static str {
    match blocked {
        Blocked::Quarantined => {
            "The changes are quarantined pending audit; nothing is served until an audit releases them."
        }
        Blocked::Escalated => "The audit escalated these changes; only the user can release them.",
        Blocked::Rejected => "The audit rejected these changes; the verdict gives the reasons.",
        Blocked::Withheld => {
            "No patch was kept: the change touches protected paths or could not be turned into a patch."
        }
        Blocked::TooLarge => "The patch exceeds the artifact size limit, so none of it was kept.",
        Blocked::Missing => "No such artifact is stored.",
        Blocked::Expired => "The artifact is past its retention period.",
    }
}

fn refusal(
    task_id: &str,
    artifact_id: &str,
    blocked: Blocked,
    manifest: Option<(&Artifact, Option<chrono::DateTime<Utc>>)>,
) -> Value {
    let mut body = json!({
        "error": blocked.code(),
        "task_id": task_id,
        "artifact_id": artifact_id,
        "message": explain(blocked),
    });
    if let Some((artifact, expires_at)) = manifest {
        body["manifest"] = json!(artifact.manifest(expires_at));
    }
    let mut result = handlers::text_tool_result(&body);
    result["isError"] = json!(true);
    result
}

fn text<'a>(params: &'a Value, key: &str) -> Result<&'a str, String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing required argument: {key}"))
}

pub(crate) async fn handle_get_artifact(
    manager: &TaskManager,
    params: &Value,
) -> Result<Value, String> {
    let task_id = text(params, "task_id")?;
    let artifact_id = text(params, "artifact_id")?;
    let offset = super::results::optional_index(params, "offset")?.unwrap_or(0);
    let limit = super::results::optional_index(params, "limit")?.unwrap_or(DEFAULT_PAGE_BYTES);
    if !(1..=MAX_PAGE_BYTES).contains(&limit) {
        return Err(format!("limit must be between 1 and {MAX_PAGE_BYTES}"));
    }
    let id = TaskId(task_id.to_string());
    let missing = || refusal(task_id, artifact_id, Blocked::Missing, None);
    let Some((true, artifacts)) = manager.artifact_lookup(&id).await else {
        return Ok(missing());
    };
    let Some(artifact) = artifacts.iter().find(|a| a.id() == artifact_id) else {
        return Ok(missing());
    };
    let expires_at = manager.artifact_expiry(&id);
    let shown = Some((artifact, expires_at));
    if expires_at.is_some_and(|at| at <= Utc::now()) {
        return Ok(refusal(task_id, artifact_id, Blocked::Expired, shown));
    }
    let bytes = match artifact.released_bytes() {
        Ok(bytes) => bytes,
        Err(blocked) => return Ok(refusal(task_id, artifact_id, blocked, shown)),
    };
    if offset > bytes.len() {
        return Err(format!(
            "offset {offset} is past the artifact's {} bytes",
            bytes.len()
        ));
    }
    let end = bytes.len().min(offset + limit);
    let body = json!({
        "task_id": task_id,
        "artifact_id": artifact_id,
        "offset": offset,
        "length": end - offset,
        "size": bytes.len(),
        "sha256": artifact.sha256(),
        "next_offset": (end < bytes.len()).then_some(end),
        "data_base64": base64_encode(&bytes[offset..end]),
    });
    Ok(json!({
        "content": [{ "type": "text", "text": body.to_string() }],
        "isError": false,
    }))
}

#[cfg(test)]
mod tests {
    use crate::artifacts::gate::tests::{
        artifact, capture_with, secret_diagnostics, secret_result, SECRET,
    };
    use crate::artifacts::patch_tests::{apply_to_base, base_repo, mixed_changes, run_git};
    use crate::artifacts::tests::verdict_for;
    use crate::artifacts::{sha256_hex, Artifact, Decision, WITHHELD_TEXT};
    use crate::changes::{base64_decode, base64_encode, CapturedFile, ChangeCapture, ChangeStatus};
    use crate::mcp::jsonrpc::{JsonRpcRequest, JsonRpcResponse};
    use crate::mcp::NannaMcpServer;
    use crate::result_store::{ResultStore, RESULTS_DIR};
    use crate::task::{TaskId, TaskManager, TaskResult, TaskStatus};
    use async_trait::async_trait;
    use model::provider::{ModelProvider, ModelResult};
    use model::types::{ChatRequest, ChatResponse, ModelInfo};
    use serde_json::{json, Value};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    struct NoopProvider;

    #[async_trait]
    impl ModelProvider for NoopProvider {
        async fn chat(&self, _: ChatRequest) -> ModelResult<ChatResponse> {
            unimplemented!()
        }
        async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
        async fn health_check(&self) -> ModelResult<()> {
            Ok(())
        }
        fn provider_name(&self) -> &'static str {
            "noop"
        }
    }

    fn server_with(manager: Arc<TaskManager>) -> NannaMcpServer {
        NannaMcpServer::new(
            manager,
            Arc::new(NoopProvider),
            crate::auditor::test_support::fixture_gate(),
            100,
        )
    }

    fn server() -> NannaMcpServer {
        server_with(Arc::new(TaskManager::new(0)))
    }

    async fn server_over(dir: &Path) -> NannaMcpServer {
        let manager = Arc::new(TaskManager::new(0));
        let store = ResultStore::open(dir, Duration::from_secs(86400)).unwrap();
        manager.attach_result_store(Arc::new(store)).await;
        server_with(manager)
    }

    async fn rpc(server: &NannaMcpServer, method: &str, params: Value) -> JsonRpcResponse {
        server
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: method.to_string(),
                params: Some(params),
            })
            .await
    }

    async fn tool(server: &NannaMcpServer, name: &str, arguments: Value) -> Value {
        let response = rpc(
            server,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await;
        assert!(response.error.is_none(), "{:?}", response.error);
        response.result.unwrap()
    }

    async fn refused_code(server: &NannaMcpServer, name: &str, arguments: Value) -> i32 {
        let response = rpc(
            server,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await;
        response.error.expect("an error").code
    }

    fn body(result: &Value) -> Value {
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn assign(server: &NannaMcpServer) -> TaskId {
        let reply = tool(
            server,
            "assign_task",
            json!({
                "description": "Add the thing",
                "repo_path": crate::auditor::test_support::shared_repo().to_str().unwrap(),
                "identity": "rust-implementer",
            }),
        )
        .await;
        TaskId(body(&reply)["task_id"].as_str().unwrap().to_string())
    }

    async fn finish(server: &NannaMcpServer, status: TaskStatus) -> TaskId {
        let id = assign(server).await;
        server.task_manager.finish_for_test(&id, status).await;
        id
    }

    fn completed(result: TaskResult) -> TaskStatus {
        TaskStatus::Completed {
            finished_at: chrono::Utc::now(),
            result,
        }
    }

    fn secret_file() -> CapturedFile {
        CapturedFile {
            path: "a.rs".to_string(),
            old_path: None,
            status: ChangeStatus::Added,
            binary: false,
            content: Some(SECRET.as_bytes().to_vec()),
            size: SECRET.len(),
            capture_truncated: false,
        }
    }

    fn capture(artifacts: Vec<Artifact>) -> ChangeCapture {
        ChangeCapture {
            base_ref: Some("abc".to_string()),
            files: vec![secret_file()],
            ..capture_with(artifacts)
        }
    }

    fn done(artifacts: Vec<Artifact>) -> TaskStatus {
        completed(secret_result(Some(capture(artifacts))))
    }

    fn failed(error_type: &str, artifacts: Option<Vec<Artifact>>) -> TaskStatus {
        let mut diagnostics = secret_diagnostics(error_type, artifacts.map(capture));
        if error_type == "ProtectedPathViolation" {
            diagnostics.partial_changes = None;
        }
        TaskStatus::Failed {
            finished_at: chrono::Utc::now(),
            error: if error_type == "ProtectedPathViolation" {
                "protected path `.nanna/x`".to_string()
            } else {
                format!("error {SECRET}")
            },
            diagnostics,
        }
    }

    fn unreleased() -> Vec<(&'static str, TaskStatus)> {
        let state = |decision| vec![artifact(decision)];
        vec![
            ("quarantined", done(state(None))),
            ("escalated", done(state(Some(Decision::Escalated)))),
            ("rejected", done(state(Some(Decision::Rejected)))),
            (
                "withheld",
                done(vec![Artifact::withheld(
                    json!({"reason": "protected_path"}),
                )]),
            ),
            (
                "too_large",
                done(vec![Artifact::too_large(1 << 30, json!({}))]),
            ),
            ("missing", done(vec![])),
            ("missing", completed(secret_result(None))),
            ("quarantined", failed("BuildRegressed", Some(state(None)))),
            (
                "rejected",
                failed(
                    "MaxIterationsExceeded",
                    Some(state(Some(Decision::Rejected))),
                ),
            ),
            ("missing", failed("StateError", None)),
            ("withheld", failed("ProtectedPathViolation", None)),
        ]
    }

    fn assert_silent(label: &str, reply: &JsonRpcResponse) {
        let shown = serde_json::to_string(reply).unwrap();
        assert!(!shown.contains(SECRET), "{label}: {shown}");
        assert!(
            !shown.contains(&base64_encode(SECRET.as_bytes())),
            "{label}: {shown}"
        );
        let encoded_line = base64_encode(format!("+{SECRET}\n").as_bytes());
        assert!(!shown.contains(&encoded_line), "{label}: {shown}");
    }

    async fn silent_on_every_state(method: &str, params: impl Fn(&TaskId) -> Value) {
        let server = server();
        for (state, status) in unreleased() {
            let id = finish(&server, status).await;
            let reply = rpc(&server, method, params(&id)).await;
            assert_silent(&format!("{method} {state}"), &reply);
        }
    }

    fn call(name: &'static str, extra: Value) -> impl Fn(&TaskId) -> Value {
        move |id| {
            let mut arguments = extra.clone();
            arguments["task_id"] = json!(id.0);
            json!({ "name": name, "arguments": arguments })
        }
    }

    #[tokio::test]
    async fn unreleased_content_is_absent_from_the_compact_result() {
        silent_on_every_state("tools/call", call("get_task_result", json!({}))).await;
    }

    #[tokio::test]
    async fn unreleased_content_is_absent_from_the_full_result() {
        silent_on_every_state(
            "tools/call",
            call("get_task_result", json!({"detail": "full"})),
        )
        .await;
    }

    #[tokio::test]
    async fn unreleased_content_is_absent_from_the_task_status() {
        silent_on_every_state("tools/call", call("get_task_status", json!({}))).await;
    }

    #[tokio::test]
    async fn unreleased_content_is_absent_from_task_changes_in_every_format() {
        for extra in [
            json!({}),
            json!({"format": "diff"}),
            json!({"format": "files"}),
            json!({"path": "a.rs"}),
        ] {
            silent_on_every_state("tools/call", call("get_task_changes", extra)).await;
        }
    }

    #[tokio::test]
    async fn unreleased_content_is_absent_from_get_artifact() {
        silent_on_every_state(
            "tools/call",
            call("get_artifact", json!({"artifact_id": "patch"})),
        )
        .await;
    }

    #[tokio::test]
    async fn unreleased_content_is_absent_from_tasks_result() {
        silent_on_every_state("tasks/result", |id| json!({"taskId": id.0})).await;
    }

    #[tokio::test]
    async fn unreleased_content_is_absent_from_tasks_get_list_and_cancel() {
        for method in ["tasks/get", "tasks/list", "tasks/cancel"] {
            silent_on_every_state(method, |id| json!({"taskId": id.0})).await;
        }
        silent_on_every_state(
            "tools/call",
            |_| json!({"name": "list_tasks", "arguments": {}}),
        )
        .await;
    }

    #[tokio::test]
    async fn the_compact_result_names_the_state_lists_manifests_and_never_asks_for_a_rewrite() {
        let server = server();
        for (state, status) in unreleased() {
            let failed = matches!(status, TaskStatus::Failed { .. });
            let id = finish(&server, status).await;
            let result = tool(&server, "get_task_result", json!({"task_id": id.0})).await;
            assert_eq!(result["content"].as_array().unwrap().len(), 1, "{state}");
            let view = body(&result);
            assert_eq!(view["content_state"], state, "{view}");
            assert!(view["artifacts"].is_array(), "{view}");
            let next = view["next"].as_str().unwrap();
            assert!(!next.contains("write each file"), "{next}");
            assert!(!next.contains("get_task_changes for the files"), "{next}");
            if failed {
                assert!(view.get("result_summary").is_none(), "{view}");
            } else {
                assert_eq!(view["result_summary"], Value::Null, "{view}");
                assert_eq!(view["suggested_pr_body"], Value::Null, "{view}");
                assert!(next.contains("Do not rewrite"), "{next}");
                assert!(next.contains(state), "{next}");
            }
        }
        let id = finish(&server, done(vec![artifact(None)])).await;
        let view = body(&tool(&server, "get_task_result", json!({"task_id": id.0})).await);
        let next = view["next"].as_str().unwrap();
        assert!(next.contains("pending audit"), "{next}");
        assert_eq!(view["artifacts_total"], 1);
        let manifest = &view["artifacts"][0];
        assert_eq!(manifest["state"], "quarantined");
        assert_eq!(manifest["status"], "stored");
        assert_eq!(manifest["id"], "patch");
        assert_eq!(manifest["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(manifest["expires_at"], Value::Null);
        assert_eq!(view["no_changes"], false);
    }

    #[tokio::test]
    async fn a_rejected_artifact_shows_the_verdict_and_reasons() {
        let server = server();
        let id = finish(&server, done(vec![artifact(Some(Decision::Rejected))])).await;
        let view = body(&tool(&server, "get_task_result", json!({"task_id": id.0})).await);
        let verdict = &view["artifacts"][0]["verdict"];
        assert_eq!(verdict["decision"], "rejected");
        assert_eq!(verdict["reasons"], json!(["checked"]));
        assert_eq!(verdict["auditor"]["identity"], "artifact-auditor");
        assert_eq!(verdict["auditor"]["probe_version"], "1");
        let refused = body(
            &tool(
                &server,
                "get_artifact",
                json!({"task_id": id.0, "artifact_id": "patch"}),
            )
            .await,
        );
        assert_eq!(
            refused["manifest"]["verdict"]["reasons"],
            json!(["checked"])
        );
    }

    #[tokio::test]
    async fn the_manifest_list_is_count_bounded() {
        let server = server();
        let many = (0..30).map(|_| artifact(None)).collect();
        let id = finish(&server, done(many)).await;
        let result = tool(&server, "get_task_result", json!({"task_id": id.0})).await;
        let view = body(&result);
        assert_eq!(view["artifacts"].as_array().unwrap().len(), 8);
        assert_eq!(view["artifacts_total"], 30);
        assert!(result["content"][0]["text"].as_str().unwrap().len() < 8 * 1024);
    }

    #[tokio::test]
    async fn the_worst_case_compact_result_stays_under_8_kib() {
        let server = server();
        let files: Vec<Value> = (0..20)
            .map(|n| json!({"path": format!("{}{n:02}", "d".repeat(47)), "insertions": 1, "deletions": 1, "binary": false}))
            .collect();
        let meta = json!({
            "base_ref": "a".repeat(40),
            "result_tree": "b".repeat(40),
            "format": "git diff --binary --full-index",
            "diffstat": {"files_changed": 20, "insertions": 20, "deletions": 20, "files_truncated": false, "files": files},
        });
        let heavy = || {
            let mut patch = Artifact::patch(b"+x\n".to_vec(), meta.clone());
            let mut verdict = verdict_for(&patch, Decision::Rejected);
            verdict.reasons = vec!["r".repeat(200); 10];
            patch.apply(verdict).unwrap();
            patch
        };
        let mut status = done((0..8).map(|_| heavy()).collect());
        if let TaskStatus::Completed { result, .. } = &mut status {
            result.files_modified = (0..3000)
                .map(|n| format!("src/module_{n}/file.rs"))
                .collect();
        }
        let id = finish(&server, status).await;
        let result = tool(&server, "get_task_result", json!({"task_id": id.0})).await;
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.len() < 8 * 1024, "{}", text.len());
        let view = body(&result);
        assert_eq!(view["artifacts_total"], 8);
        assert!(view["artifacts"].as_array().unwrap().len() < 8);
        assert!(!view["artifacts"].as_array().unwrap().is_empty());
        let one = finish(&server, done(vec![heavy()])).await;
        let result = tool(&server, "get_task_result", json!({"task_id": one.0})).await;
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.len() < 8 * 1024, "{}", text.len());
        assert_eq!(body(&result)["artifacts"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_full_result_carries_manifests_and_withheld_markers() {
        let server = server();
        let id = finish(&server, done(vec![artifact(None)])).await;
        let full = body(
            &tool(
                &server,
                "get_task_result",
                json!({"task_id": id.0, "detail": "full"}),
            )
            .await,
        );
        assert_eq!(full["content_state"], "quarantined");
        assert_eq!(full["artifacts"][0]["state"], "quarantined");
        assert_eq!(full["result_summary"], WITHHELD_TEXT);
        assert_eq!(full["changes_patch"], Value::Null);
        assert_eq!(full["format_patch"], Value::Null);
    }

    async fn get(server: &NannaMcpServer, id: &TaskId, extra: Value) -> Value {
        let mut arguments = json!({"task_id": id.0, "artifact_id": "patch"});
        for (key, value) in extra.as_object().unwrap() {
            arguments[key] = value.clone();
        }
        tool(server, "get_artifact", arguments).await
    }

    #[tokio::test]
    async fn get_artifact_has_a_distinct_error_for_every_blocked_state() {
        let server = server();
        for (state, status) in unreleased() {
            let id = finish(&server, status).await;
            let result = get(&server, &id, json!({})).await;
            assert_eq!(result["isError"], true, "{state}");
            let view = body(&result);
            assert_eq!(view["error"], state, "{view}");
            assert!(view.get("data_base64").is_none());
            assert!(view["message"].as_str().is_some_and(|m| !m.is_empty()));
        }
    }

    #[tokio::test]
    async fn get_artifact_reports_unknown_unfinished_and_expired_ids() {
        let dir = tempfile::tempdir().unwrap();
        let server = server_over(dir.path()).await;
        let gone = get(&server, &TaskId("nobody".into()), json!({})).await;
        assert_eq!(gone["isError"], true);
        assert_eq!(body(&gone)["error"], "missing");
        let working = assign(&server).await;
        assert_eq!(
            body(&get(&server, &working, json!({})).await)["error"],
            "missing"
        );
        let id = finish(&server, done(vec![artifact(Some(Decision::Released))])).await;
        let unknown = tool(
            &server,
            "get_artifact",
            json!({"task_id": id.0, "artifact_id": "../../etc/passwd"}),
        )
        .await;
        assert_eq!(body(&unknown)["error"], "missing");
        assert_eq!(get(&server, &id, json!({})).await["isError"], false);
        let manifest = body(&tool(&server, "get_task_result", json!({"task_id": id.0})).await)
            ["artifacts"][0]
            .clone();
        assert!(manifest["expires_at"].is_string(), "{manifest}");
        std::fs::File::options()
            .write(true)
            .open(dir.path().join(RESULTS_DIR).join(format!("{}.json", id.0)))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 86400))
            .unwrap();
        let expired = get(&server, &id, json!({})).await;
        assert_eq!(expired["isError"], true);
        assert_eq!(body(&expired)["error"], "expired");
        assert_silent_value(&expired);
    }

    fn assert_silent_value(value: &Value) {
        let shown = value.to_string();
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(!shown.contains("data_base64"), "{shown}");
    }

    #[tokio::test]
    async fn get_artifact_rejects_bad_arguments() {
        let server = server();
        let released = artifact(Some(Decision::Released));
        let size = released.size().unwrap();
        let id = finish(&server, done(vec![released])).await;
        for arguments in [
            json!({}),
            json!({"task_id": id.0}),
            json!({"artifact_id": "patch"}),
            json!({"task_id": id.0, "artifact_id": 7}),
            json!({"task_id": id.0, "artifact_id": "patch", "offset": "x"}),
            json!({"task_id": id.0, "artifact_id": "patch", "offset": size + 1}),
            json!({"task_id": id.0, "artifact_id": "patch", "limit": 0}),
            json!({"task_id": id.0, "artifact_id": "patch", "limit": 1_048_577}),
        ] {
            assert_eq!(
                refused_code(&server, "get_artifact", arguments.clone()).await,
                -32602,
                "{arguments}"
            );
        }
        let end = body(&get(&server, &id, json!({"offset": size, "limit": 1_048_576})).await);
        assert_eq!(end["length"], 0);
        assert_eq!(end["next_offset"], Value::Null);
        let augmented = rpc(
            &server,
            "tools/call",
            json!({"name": "get_artifact", "arguments": {}, "task": {}}),
        )
        .await;
        assert_eq!(augmented.error.unwrap().code, -32601);
    }

    async fn download(server: &NannaMcpServer, id: &TaskId) -> (Vec<u8>, usize, Value) {
        let mut bytes = Vec::new();
        let mut offset = json!(0);
        let mut pages = 0;
        loop {
            let mut arguments = json!({"offset": offset});
            if pages >= 3 {
                arguments["limit"] = json!(11_264);
            }
            let reply = get(server, id, arguments).await;
            if pages >= 3 {
                assert!(reply_bytes(&reply) <= 16 * 1024, "{}", reply_bytes(&reply));
            }
            let page = body(&reply);
            let chunk = base64_decode(page["data_base64"].as_str().unwrap()).unwrap();
            assert_eq!(page["offset"], bytes.len());
            assert_eq!(page["length"], chunk.len());
            if pages < 3 {
                assert_eq!(chunk.len(), 12 * 1024);
                assert!(reply_bytes(&reply) > 16 * 1024);
            }
            bytes.extend(chunk);
            pages += 1;
            offset = page["next_offset"].clone();
            if offset.is_null() {
                return (bytes, pages, page);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_patch_over_5_mb_round_trips_to_an_identical_tree_through_paging() {
        let repo = base_repo();
        let base = run_git(repo.path(), &["rev-parse", "HEAD"]);
        let task = format!("artifact-trip-{}", uuid::Uuid::new_v4().simple());
        let mut workspace =
            crate::workspace::TaskWorkspace::create(repo.path(), &task, "HEAD").unwrap();
        mixed_changes(&workspace.workspace_path, 5_500_000);
        let extracted = workspace.extract_changes();
        let captured = crate::artifacts::capture(
            &workspace.workspace_path,
            &workspace.task_id,
            workspace.protected(),
            &extracted,
            None,
        )
        .unwrap();
        let tree = run_git(&workspace.workspace_path, &["write-tree"]);
        workspace.cleanup().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let first = server_over(dir.path()).await;
        let built = captured.artifacts[0].clone();
        let mut result = secret_result(Some(captured));
        result.changes_patch = None;
        result.format_patch = None;
        let id = finish(&first, completed(result)).await;
        assert_eq!(
            body(&get(&first, &id, json!({})).await)["error"],
            "quarantined"
        );
        first
            .task_manager
            .apply_artifact_verdict(&id, "patch", verdict_for(&built, Decision::Released))
            .await
            .unwrap();
        drop(first);
        let second = server_over(dir.path()).await;

        let manifest = body(&tool(&second, "get_task_result", json!({"task_id": id.0})).await)
            ["artifacts"][0]
            .clone();
        let (bytes, pages, last) = download(&second, &id).await;
        assert!(bytes.len() > 5 * 1024 * 1024, "{}", bytes.len());
        assert!(pages > 4);
        assert_eq!(manifest["size"], bytes.len());
        assert_eq!(manifest["sha256"], sha256_hex(&bytes).as_str());
        assert_eq!(last["sha256"], manifest["sha256"]);
        assert_eq!(last["size"], manifest["size"]);
        assert_eq!(manifest["meta"]["base_ref"], base.as_str());
        assert_eq!(manifest["meta"]["result_tree"], tree.as_str());
        assert_eq!(apply_to_base(repo.path(), &base, &bytes), tree);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("rename to moved.txt"));
        assert!(text.contains("deleted file mode"));
        assert!(text.contains("GIT binary patch"));

        let mut tampered = bytes.clone();
        tampered[100] ^= 1;
        assert_ne!(manifest["sha256"], sha256_hex(&tampered).as_str());
        let truncated = &bytes[..bytes.len() - 1];
        assert_ne!(manifest["size"], truncated.len());
        assert_ne!(manifest["sha256"], sha256_hex(truncated).as_str());

        std::fs::write(repo.path().join("elsewhere.txt"), "moved on\n").unwrap();
        run_git(repo.path(), &["add", "-A"]);
        run_git(repo.path(), &["commit", "-q", "-m", "later"]);
        let wrong = run_git(repo.path(), &["rev-parse", "HEAD"]);
        assert_ne!(manifest["meta"]["base_ref"], wrong.as_str());
        assert_ne!(
            apply_to_base(repo.path(), &wrong, &bytes),
            manifest["meta"]["result_tree"].as_str().unwrap()
        );
    }

    fn released_with(bytes: Vec<u8>) -> TaskStatus {
        let mut patch = Artifact::patch(bytes, json!({"base_ref": "abc", "result_tree": "def"}));
        patch
            .apply(verdict_for(&patch, Decision::Released))
            .unwrap();
        let mut result = secret_result(Some(capture(vec![patch])));
        result.result_summary = "Added the thing.".to_string();
        completed(result)
    }

    #[tokio::test]
    async fn a_small_released_patch_is_inline_as_a_second_plain_block() {
        let server = server();
        let patch = "diff --git a/a b/a\n+say \"hi\"\n";
        let id = finish(&server, released_with(patch.into())).await;
        let result = tool(&server, "get_task_result", json!({"task_id": id.0})).await;
        assert_eq!(result["content"][1]["type"], "text");
        assert_eq!(result["content"][1]["text"], patch);
        let view = body(&result);
        assert_eq!(view["content_state"], "released");
        assert_eq!(view["result_summary"], "Added the thing.");
        assert_eq!(view["suggested_pr_body"], "Added the thing.");
        let next = view["next"].as_str().unwrap();
        assert!(next.contains("get_artifact"), "{next}");
        assert!(next.contains("git apply"), "{next}");
        assert!(!next.contains("write each file"), "{next}");
    }

    #[tokio::test]
    async fn a_patch_that_does_not_fit_or_is_not_text_is_never_inlined_in_part() {
        let server = server();
        let first = finish(&server, released_with(b"+x\n".to_vec())).await;
        let result = tool(&server, "get_task_result", json!({"task_id": first.0})).await;
        let head = result["content"][0]["text"].as_str().unwrap().len();
        let room = 8 * 1024 - head;
        for (bytes, inline) in [
            ("x".repeat(room - 100).into_bytes(), true),
            ("x".repeat(room + 100).into_bytes(), false),
            (vec![b'+', 0xff, b'\n'], false),
        ] {
            let id = finish(&server, released_with(bytes)).await;
            let result = tool(&server, "get_task_result", json!({"task_id": id.0})).await;
            let blocks = result["content"].as_array().unwrap();
            assert_eq!(blocks.len(), if inline { 2 } else { 1 });
            let total: usize = blocks
                .iter()
                .map(|block| block["text"].as_str().unwrap().len())
                .sum();
            assert!(total < 8 * 1024, "{total}");
        }
    }

    fn reply_bytes(result: &Value) -> usize {
        result["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["text"].as_str().unwrap().len())
            .sum()
    }

    #[tokio::test]
    async fn task_changes_pages_the_released_diff_within_12_kib() {
        let server = server();
        let patch = "+caf\u{e9} \"quoted\" \\ line\n".repeat(1500);
        assert!(patch.len() > 34 * 1000);
        let id = finish(&server, released_with(patch.clone().into_bytes())).await;
        let mut offset = json!(0);
        let mut joined = String::new();
        while !offset.is_null() {
            let result = tool(
                &server,
                "get_task_changes",
                json!({"task_id": id.0, "offset": offset}),
            )
            .await;
            assert!(reply_bytes(&result) <= 12 * 1024);
            let head = body(&result);
            assert_eq!(head["format"], "diff");
            assert_eq!(head["base_ref"], "abc");
            assert_eq!(head["result_tree"], "def");
            assert_eq!(head["size"], patch.len());
            assert_eq!(head["sha256"], sha256_hex(patch.as_bytes()).as_str());
            assert_eq!(head["total_files"], 1);
            joined.push_str(result["content"][1]["text"].as_str().unwrap());
            offset = head["next_offset"].clone();
        }
        assert_eq!(joined, patch);
        let small = tool(
            &server,
            "get_task_changes",
            json!({"task_id": id.0, "format": "diff", "offset": 4, "limit": 1}),
        )
        .await;
        assert_eq!(small["content"][1]["text"], "\u{e9}");
        assert_eq!(body(&small)["next_offset"], 6);
        for arguments in [
            json!({"task_id": id.0, "offset": 5}),
            json!({"task_id": id.0, "offset": patch.len() + 1}),
            json!({"task_id": id.0, "format": "diff", "path": "a.rs"}),
            json!({"task_id": id.0, "format": "zip"}),
            json!({"task_id": id.0, "format": 3}),
        ] {
            assert_eq!(
                refused_code(&server, "get_task_changes", arguments.clone()).await,
                -32602,
                "{arguments}"
            );
        }
    }

    #[tokio::test]
    async fn a_released_diff_that_is_not_utf8_points_at_get_artifact() {
        let server = server();
        let id = finish(&server, released_with(vec![0xff, b'\n'])).await;
        let result = tool(&server, "get_task_changes", json!({"task_id": id.0})).await;
        assert_eq!(result["isError"], true);
        assert!(body(&result)["message"]
            .as_str()
            .unwrap()
            .contains("get_artifact"));
    }

    #[tokio::test]
    async fn task_changes_files_stay_within_12_kib_for_a_34_kb_change() {
        let server = server();
        let mut status = released_with(b"+x\n".to_vec());
        let content = "let s = \"a\\b\";\n".repeat(2300);
        if let TaskStatus::Completed { result, .. } = &mut status {
            let changes = result.changes.as_mut().unwrap();
            changes.files[0].content = Some(content.clone().into_bytes());
            changes.files[0].size = content.len();
        }
        let id = finish(&server, status).await;
        let listed = tool(
            &server,
            "get_task_changes",
            json!({"task_id": id.0, "format": "files"}),
        )
        .await;
        assert!(reply_bytes(&listed) <= 12 * 1024);
        assert_eq!(body(&listed)["files"][0]["truncated"], true);
        let mut offset = json!(0);
        let mut joined = String::new();
        while !offset.is_null() {
            let result = tool(
                &server,
                "get_task_changes",
                json!({"task_id": id.0, "path": "a.rs", "offset": offset}),
            )
            .await;
            assert!(reply_bytes(&result) <= 12 * 1024);
            let page = body(&result);
            joined.push_str(page["files"][0]["content"].as_str().unwrap());
            offset = page["next_offset"].clone();
        }
        assert_eq!(joined, content);
    }
}
