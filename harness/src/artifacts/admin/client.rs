use super::protocol::{Request, Response};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot reach the daemon's admin socket at {path}: {source}")]
    Connect {
        path: String,
        source: std::io::Error,
    },
    #[error("the admin socket did not answer: {0}")]
    Exchange(String),
    #[error("{0}")]
    Refused(String),
}

pub async fn call(socket: &Path, request: &Request) -> Result<Response, ClientError> {
    let exchange = async {
        let mut stream =
            UnixStream::connect(socket)
                .await
                .map_err(|source| ClientError::Connect {
                    path: socket.display().to_string(),
                    source,
                })?;
        let mut line = serde_json::to_string(request).unwrap_or_default();
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .await
            .map_err(|e| ClientError::Exchange(e.to_string()))?;
        let mut reader = BufReader::new(stream.take(MAX_RESPONSE_BYTES));
        let mut reply = String::new();
        reader
            .read_line(&mut reply)
            .await
            .map_err(|e| ClientError::Exchange(e.to_string()))?;
        serde_json::from_str::<Response>(reply.trim())
            .map_err(|e| ClientError::Exchange(format!("unreadable reply: {e}")))
    };
    tokio::time::timeout(CALL_TIMEOUT, exchange)
        .await
        .map_err(|_| ClientError::Exchange("timed out".to_string()))?
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => "-".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn short(value: &Value) -> String {
    text(value).chars().take(12).collect()
}

pub fn render(request: &Request, response: &Response) -> String {
    let data = &response.data;
    match request {
        Request::List { .. } => {
            let rows = data["artifacts"].as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                return "no artifacts\n".to_string();
            }
            let mut out = String::new();
            for row in rows {
                let reasons = row["reasons"]
                    .as_array()
                    .map(|reasons| reasons.iter().map(text).collect::<Vec<_>>().join("; "))
                    .unwrap_or_default();
                let waiting = match &row["waiting_for_model_since"] {
                    Value::Null => String::new(),
                    since => format!("  [waiting for model access since {}]", text(since)),
                };
                out.push_str(&format!(
                    "{}  {:<11} {:>9}  {}  {}{}\n",
                    text(&row["task_id"]),
                    text(&row["state"]),
                    text(&row["size"]),
                    short(&row["sha256"]),
                    reasons,
                    waiting
                ));
            }
            out
        }
        Request::Show { .. } => {
            let manifest = &data["manifest"];
            let verdict = &manifest["verdict"];
            let mut out = format!(
                "task: {}\ndescription: {}\nstate: {}\nstatus: {}\nsize: {}\nsha256: {}\nbase_ref: {}\nresult_tree: {}\n",
                text(&data["task_id"]),
                text(&data["description"]),
                text(&manifest["state"]),
                text(&manifest["status"]),
                text(&manifest["size"]),
                text(&manifest["sha256"]),
                text(&manifest["meta"]["base_ref"]),
                text(&manifest["meta"]["result_tree"]),
            );
            if !data["waiting_for_model_since"].is_null() {
                out.push_str(&format!(
                    "waiting: for model access since {}\n",
                    text(&data["waiting_for_model_since"])
                ));
            }
            if verdict.is_null() {
                out.push_str("verdict: none (still quarantined)\n");
                return out;
            }
            out.push_str(&format!(
                "verdict: {} by {} ({})\n",
                text(&verdict["decision"]),
                text(&verdict["auditor"]["identity"]),
                text(&verdict["auditor"]["probe_version"]),
            ));
            for reason in verdict["reasons"].as_array().into_iter().flatten() {
                out.push_str(&format!("  reason: {}\n", text(reason)));
            }
            let audit = &verdict["audit"];
            if !audit.is_null() {
                out.push_str(&format!(
                    "audit: {} ms, model {}, {} chunks, tokens {}/{}, escalation {}\n",
                    text(&audit["wall_ms"]),
                    text(&audit["model"]),
                    text(&audit["chunks"]),
                    text(&audit["tokens"]["prompt"]),
                    text(&audit["tokens"]["completion"]),
                    text(&audit["escalation_reason"]),
                ));
                for probe in audit["probes"].as_array().into_iter().flatten() {
                    out.push_str(&format!(
                        "  probe {} {} ({})\n",
                        text(&probe["probe"]),
                        text(&probe["outcome"]),
                        text(&probe["findings"]),
                    ));
                }
                for finding in audit["findings"].as_array().into_iter().flatten() {
                    out.push_str(&format!(
                        "  finding {} {} {}:{}\n",
                        text(&finding["probe"]),
                        text(&finding["code"]),
                        text(&finding["path"]),
                        text(&finding["line"]),
                    ));
                }
            }
            let coverage = &verdict["coverage"];
            if !coverage.is_null() {
                out.push_str(&format!(
                    "coverage: {} ranges over {} bytes, {} chunk errors, overlaps {}\n",
                    coverage["ranges"].as_array().map_or(0, Vec::len),
                    text(&coverage["size"]),
                    text(&coverage["chunk_errors"]),
                    text(&data["overlapping_coverage"]),
                ));
            }
            if !data["prior_verdict"].is_null() {
                out.push_str(&format!(
                    "overrode: {} by {}\n",
                    text(&data["prior_verdict"]["decision"]),
                    text(&data["prior_verdict"]["auditor"]["identity"]),
                ));
            }
            out
        }
        Request::Approve { .. } | Request::Deny { .. } => format!(
            "{} {} by {} (sha256 {})\n",
            text(&data["state"]),
            text(&data["task_id"]),
            text(&data["auditor"]),
            short(&data["sha256"]),
        ),
    }
}

pub async fn run_command(socket: &Path, request: Request) -> Result<String, ClientError> {
    let response = call(socket, &request).await?;
    if !response.ok {
        return Err(ClientError::Refused(
            response.error.unwrap_or_else(|| "refused".to_string()),
        ));
    }
    Ok(render(&request, &response))
}
