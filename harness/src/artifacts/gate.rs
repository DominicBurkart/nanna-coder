use super::{Artifact, Blocked};
use crate::effects::EffectRecord;
use crate::entities::context::types::ToolCallRecord;
use crate::task::{BuildCheck, TaskStatus};
use serde_json::json;
use std::borrow::Cow;

pub const WITHHELD_TEXT: &str = "[withheld until the task's artifacts are released]";
const PROTECTED_ERROR_TYPE: &str = "ProtectedPathViolation";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Open,
    Released,
    Closed(Blocked),
}

pub fn artifacts_of(status: &TaskStatus) -> Vec<Artifact> {
    match status {
        TaskStatus::Completed { result, .. } => result
            .changes
            .as_ref()
            .map(|capture| capture.artifacts.clone())
            .unwrap_or_default(),
        TaskStatus::Failed {
            finished_at,
            diagnostics,
            ..
        } => match &diagnostics.changes {
            Some(capture) => capture.artifacts.clone(),
            None if diagnostics.error_type == PROTECTED_ERROR_TYPE => {
                vec![Artifact::withheld(json!({ "reason": "protected_path" })).dated(*finished_at)]
            }
            None => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn has_changes(status: &TaskStatus) -> bool {
    match status {
        TaskStatus::Completed { result, .. } => {
            result.changes.is_some()
                || result.changes_patch.is_some()
                || result.format_patch.is_some()
                || !result.files_modified.is_empty()
        }
        TaskStatus::Failed { diagnostics, .. } => {
            diagnostics.changes.is_some()
                || diagnostics.partial_changes.is_some()
                || diagnostics.error_type == PROTECTED_ERROR_TYPE
        }
        _ => false,
    }
}

pub fn gate(status: &TaskStatus) -> Gate {
    if !has_changes(status) {
        return Gate::Open;
    }
    let artifacts = artifacts_of(status);
    if artifacts.is_empty() {
        return Gate::Closed(Blocked::Missing);
    }
    match artifacts.iter().find_map(Artifact::blocked) {
        Some(blocked) => Gate::Closed(blocked),
        None => Gate::Released,
    }
}

pub fn client_error(status: &TaskStatus) -> Option<String> {
    let TaskStatus::Failed {
        error, diagnostics, ..
    } = status
    else {
        return None;
    };
    let hidden =
        matches!(gate(status), Gate::Closed(_)) && diagnostics.error_type != PROTECTED_ERROR_TYPE;
    Some(if hidden {
        format!("{WITHHELD_TEXT} (error_type {})", diagnostics.error_type)
    } else {
        error.clone()
    })
}

fn without_content(record: &ToolCallRecord) -> ToolCallRecord {
    ToolCallRecord {
        tool_name: WITHHELD_TEXT.to_string(),
        arguments: serde_json::Value::Null,
        call_id: String::new(),
        result: String::new(),
        effect: record
            .effect
            .as_ref()
            .map(|effect| EffectRecord::new(effect.class)),
    }
}

pub fn client_view(status: &TaskStatus) -> Cow<'_, TaskStatus> {
    let gate = gate(status);
    if gate == Gate::Open {
        return Cow::Borrowed(status);
    }
    let message = client_error(status);
    let mut view = status.clone();
    match &mut view {
        TaskStatus::Completed { result, .. } => {
            if gate != Gate::Released {
                result.result_summary = WITHHELD_TEXT.to_string();
                if let Some(BuildCheck::Inconclusive { reason }) = &mut result.build_check {
                    *reason = WITHHELD_TEXT.to_string();
                }
            }
            result.changes_patch = None;
            result.format_patch = None;
            result.tool_calls_made = result.tool_calls_made.iter().map(without_content).collect();
            result.denials.clear();
            result.action_audit.clear();
            result.blast_radius = None;
            result.qa_summary = Default::default();
        }
        TaskStatus::Failed {
            error, diagnostics, ..
        } => {
            *error = message.unwrap_or_default();
            diagnostics.partial_changes = None;
            diagnostics.last_tool_call = diagnostics.last_tool_call.as_ref().map(without_content);
            diagnostics.tool_call_history = diagnostics
                .tool_call_history
                .iter()
                .map(without_content)
                .collect();
            diagnostics.last_agent_state = None;
            diagnostics.conversation_snapshot = None;
            diagnostics.denials.clear();
            diagnostics.action_audit.clear();
        }
        _ => {}
    }
    Cow::Owned(view)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::artifacts::tests::verdict_for;
    use crate::artifacts::Decision;
    use crate::changes::ChangeCapture;
    use crate::effects::EffectClass;
    use crate::task::{FailureDiagnostics, TaskResult};
    use chrono::Utc;
    use model::types::ChatMessage;

    pub(crate) const SECRET: &str = "S3CRET-CONTENT";

    fn record() -> ToolCallRecord {
        ToolCallRecord {
            tool_name: format!("tool-{SECRET}"),
            arguments: json!({ "content": SECRET }),
            call_id: format!("call-{SECRET}"),
            result: SECRET.to_string(),
            effect: Some(EffectRecord::new(EffectClass::Workspace)),
        }
    }

    pub(crate) fn artifact(decision: Option<Decision>) -> Artifact {
        let mut artifact = Artifact::patch(format!("+{SECRET}\n").into_bytes(), json!({}));
        if let Some(decision) = decision {
            artifact.apply(verdict_for(&artifact, decision)).unwrap();
        }
        artifact
    }

    pub(crate) fn capture_with(artifacts: Vec<Artifact>) -> ChangeCapture {
        ChangeCapture {
            artifacts,
            ..ChangeCapture::default()
        }
    }

    pub(crate) fn secret_result(changes: Option<ChangeCapture>) -> TaskResult {
        TaskResult {
            result_summary: format!("summary {SECRET}"),
            changes_patch: Some(format!("patch {SECRET}")),
            format_patch: Some(format!("mail {SECRET}")),
            files_modified: vec!["a.rs".to_string()],
            tool_calls_made: vec![record()],
            denials: vec![],
            action_audit: vec![],
            iterations: 1,
            model_used: "m".to_string(),
            blast_radius: None,
            qa_summary: Default::default(),
            budget: Default::default(),
            changes,
            tools_unavailable: vec![],
            build_check: Some(BuildCheck::Inconclusive {
                reason: SECRET.to_string(),
            }),
        }
    }

    pub(crate) fn secret_diagnostics(
        error_type: &str,
        changes: Option<ChangeCapture>,
    ) -> FailureDiagnostics {
        FailureDiagnostics {
            error_type: error_type.to_string(),
            iterations_completed: 2,
            last_tool_call: Some(record()),
            partial_changes: Some(format!("partial {SECRET}")),
            tool_call_history: vec![record()],
            last_agent_state: Some(SECRET.to_string()),
            conversation_snapshot: Some(vec![ChatMessage::user(SECRET)]),
            denials: vec![],
            action_audit: vec![],
            changes,
            tools_unavailable: vec![],
        }
    }

    fn completed(result: TaskResult) -> TaskStatus {
        TaskStatus::Completed {
            finished_at: Utc::now(),
            result,
        }
    }

    fn failed(diagnostics: FailureDiagnostics) -> TaskStatus {
        TaskStatus::Failed {
            finished_at: Utc::now(),
            error: format!("error {SECRET}"),
            diagnostics,
        }
    }

    fn wire(status: &TaskStatus) -> String {
        match client_view(status).as_ref() {
            TaskStatus::Completed { result, .. } => result.to_json().to_string(),
            TaskStatus::Failed {
                error, diagnostics, ..
            } => format!("{error}{}", diagnostics.to_json()),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn a_task_without_changes_is_open_and_passes_through() {
        let mut result = secret_result(None);
        result.changes_patch = None;
        result.format_patch = None;
        result.files_modified.clear();
        let status = completed(result);
        assert_eq!(gate(&status), Gate::Open);
        assert!(matches!(client_view(&status), Cow::Borrowed(_)));
        let mut diagnostics = secret_diagnostics("NoProgress", None);
        diagnostics.partial_changes = None;
        let status = failed(diagnostics);
        assert_eq!(gate(&status), Gate::Open);
        assert_eq!(client_error(&status), Some(format!("error {SECRET}")));
        for status in [TaskStatus::Pending, TaskStatus::Auditing] {
            assert_eq!(gate(&status), Gate::Open);
            assert!(artifacts_of(&status).is_empty());
            assert_eq!(client_error(&status), None);
        }
    }

    #[test]
    fn any_sign_of_changes_without_a_released_artifact_closes_the_gate() {
        let mut only_patch = secret_result(None);
        only_patch.format_patch = None;
        only_patch.files_modified.clear();
        let mut only_mail = secret_result(None);
        only_mail.changes_patch = None;
        only_mail.files_modified.clear();
        let mut only_files = secret_result(None);
        only_files.changes_patch = None;
        only_files.format_patch = None;
        for result in [only_patch, only_mail, only_files] {
            assert_eq!(gate(&completed(result)), Gate::Closed(Blocked::Missing));
        }
        let status = completed(secret_result(Some(capture_with(vec![]))));
        assert_eq!(gate(&status), Gate::Closed(Blocked::Missing));
        let status = failed(secret_diagnostics("BuildRegressed", None));
        assert_eq!(gate(&status), Gate::Closed(Blocked::Missing));
    }

    #[test]
    fn the_gate_follows_the_artifact_state_and_needs_every_artifact_released() {
        for (decision, expected) in [
            (None, Gate::Closed(Blocked::Quarantined)),
            (Some(Decision::Escalated), Gate::Closed(Blocked::Escalated)),
            (Some(Decision::Rejected), Gate::Closed(Blocked::Rejected)),
            (Some(Decision::Released), Gate::Released),
        ] {
            let capture = capture_with(vec![artifact(decision)]);
            assert_eq!(gate(&completed(secret_result(Some(capture)))), expected);
        }
        let capture = capture_with(vec![artifact(Some(Decision::Released)), artifact(None)]);
        assert_eq!(
            gate(&completed(secret_result(Some(capture)))),
            Gate::Closed(Blocked::Quarantined)
        );
    }

    #[test]
    fn a_protected_path_failure_lists_a_withheld_artifact_and_keeps_its_message() {
        let mut diagnostics = secret_diagnostics("ProtectedPathViolation", None);
        diagnostics.partial_changes = None;
        let status = failed(diagnostics);
        let artifacts = artifacts_of(&status);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].blocked(), Some(Blocked::Withheld));
        assert_eq!(artifacts_of(&status), artifacts);
        assert_eq!(gate(&status), Gate::Closed(Blocked::Withheld));
        assert_eq!(client_error(&status), Some(format!("error {SECRET}")));
        let TaskStatus::Failed { diagnostics, .. } = client_view(&status).into_owned() else {
            panic!("failed");
        };
        assert!(!diagnostics.to_json().to_string().contains(SECRET));
    }

    #[test]
    fn a_closed_view_carries_no_content_but_keeps_counts_and_effect_classes() {
        for status in [
            completed(secret_result(Some(capture_with(vec![artifact(None)])))),
            failed(secret_diagnostics(
                "BuildRegressed",
                Some(capture_with(vec![artifact(None)])),
            )),
        ] {
            let shown = wire(&status);
            assert!(!shown.contains(SECRET), "{shown}");
            assert!(shown.contains(WITHHELD_TEXT), "{shown}");
        }
        let status = completed(secret_result(Some(capture_with(vec![artifact(None)]))));
        let TaskStatus::Completed { result, .. } = client_view(&status).into_owned() else {
            panic!("completed");
        };
        assert_eq!(result.tool_calls_made.len(), 1);
        assert_eq!(result.max_effect_class(), Some(EffectClass::Workspace));
        assert_eq!(result.files_modified, ["a.rs"]);
    }

    #[test]
    fn a_released_view_restores_the_summary_but_never_the_unaudited_transcript_or_old_patches() {
        let released = || capture_with(vec![artifact(Some(Decision::Released))]);
        let status = completed(secret_result(Some(released())));
        let TaskStatus::Completed { result, .. } = client_view(&status).into_owned() else {
            panic!("completed");
        };
        assert_eq!(result.result_summary, format!("summary {SECRET}"));
        assert_eq!(
            result.build_check,
            Some(BuildCheck::Inconclusive {
                reason: SECRET.to_string()
            })
        );
        assert_eq!(result.changes_patch, None);
        assert_eq!(result.format_patch, None);
        assert!(!serde_json::to_string(&result.tool_calls_made)
            .unwrap()
            .contains(SECRET));
        let status = failed(secret_diagnostics("BuildRegressed", Some(released())));
        let TaskStatus::Failed {
            error, diagnostics, ..
        } = client_view(&status).into_owned()
        else {
            panic!("failed");
        };
        assert_eq!(error, format!("error {SECRET}"));
        assert!(!diagnostics.to_json().to_string().contains(SECRET));
    }
}
