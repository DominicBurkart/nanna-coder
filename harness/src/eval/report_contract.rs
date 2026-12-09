use super::runner::AgentStop;
use crate::agent::AgentRunReport;
use serde_json::Value;

pub(super) fn summary(report: &Value) -> Result<AgentRunReport, serde_json::Error> {
    if report["schema_version"].as_u64() != Some(2) {
        return serde_json::from_value(report.clone());
    }
    let text = |key: &str| report[key].as_str().unwrap_or_default().to_string();
    Ok(AgentRunReport {
        schema_version: 2,
        task_completed: report["task_completed"].as_bool().unwrap_or(false),
        iterations: report["iterations"].as_u64().unwrap_or(0) as usize,
        final_state: text("final_state"),
        result_summary: text("result_summary"),
        token_usage: serde_json::from_value(report["token_usage"].clone())?,
        tool_calls: Vec::new(),
    })
}

pub(super) fn assess(report: &Value) -> (AgentStop, Option<String>) {
    let completed = report["task_completed"].as_bool();
    let reason = report["terminal_reason"].as_str();
    let infrastructure = report["infrastructure_failure"].as_bool();
    let stop = match report["schema_version"].as_u64() {
        Some(1) if completed == Some(true) => AgentStop::Finished,
        Some(2) => match (reason, completed, infrastructure) {
            (Some("interrupted"), _, _) => AgentStop::Interrupted,
            (Some("completed"), Some(true), Some(false)) => AgentStop::Finished,
            (Some(reason), Some(false), Some(false)) => match reason {
                "blocked" => AgentStop::Blocked,
                "no_progress" => AgentStop::NoProgress,
                "inactivity_timeout" => AgentStop::InactivityTimeout,
                "wall_clock_exceeded" => AgentStop::WallClockExceeded,
                "max_iterations" => AgentStop::IterationLimit,
                "escalated" => AgentStop::ActionEscalated,
                _ => AgentStop::Failed,
            },
            _ => AgentStop::Failed,
        },
        _ => AgentStop::Failed,
    };
    let failure = (stop != AgentStop::Finished).then(|| {
        let detail = report["error_detail"]
            .as_str()
            .or_else(|| report["result_summary"].as_str())
            .unwrap_or_default();
        format!(
            "nanna report: schema_version={} terminal_reason={} task_completed={} \
             infrastructure_failure={} final_state={}: {detail}",
            report["schema_version"],
            reason.unwrap_or("absent"),
            report["task_completed"],
            report["infrastructure_failure"],
            report["final_state"],
        )
    });
    (stop, failure)
}
