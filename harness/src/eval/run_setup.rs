use super::scoring::write_atomic;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSetup {
    pub agent: Option<String>,
    pub agent_report_contract: bool,
    pub harness: String,
    pub dataset: String,
    pub dataset_name: String,
    pub model: String,
    pub max_iterations: usize,
    pub timeout_secs: u64,
    pub num_ctx: String,
}

const GRADING_KEYS: &[&str] = &["dataset", "dataset_name", "model"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compared {
    Everything,
    WhatGradingDependsOn,
}

pub fn fingerprint(path: &Path) -> std::io::Result<String> {
    git2::Oid::hash_file(git2::ObjectType::Blob, path)
        .map(|oid| oid.to_string())
        .map_err(std::io::Error::other)
}

pub fn check_setup(state_dir: &Path, current: &RunSetup, compared: Compared) -> Result<(), String> {
    let path = state_dir.join("run.json");
    let recorded: Option<RunSetup> = match std::fs::read(&path) {
        Ok(bytes) => Some(
            serde_json::from_slice(&bytes)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut updated = current.clone();
    if let Some(recorded) = recorded {
        let before = serde_json::to_value(&recorded).map_err(|e| e.to_string())?;
        let now = serde_json::to_value(current).map_err(|e| e.to_string())?;
        let unknown_agent = recorded.agent.is_none() || current.agent.is_none();
        let changed: Vec<String> = now
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| before[key.as_str()] != **value)
            .filter(|(key, _)| {
                !(unknown_agent && matches!(key.as_str(), "agent" | "agent_report_contract"))
            })
            .filter(|(key, _)| {
                compared == Compared::Everything || GRADING_KEYS.contains(&key.as_str())
            })
            .map(|(key, value)| format!("{key} (recorded {}, now {value})", before[key.as_str()]))
            .collect();
        if !changed.is_empty() {
            return Err(format!(
                "refusing to resume with a different setup than {}: {} changed; \
                 use a new --state-dir",
                path.display(),
                changed.join(", ")
            ));
        }
        if compared == Compared::WhatGradingDependsOn {
            return Ok(());
        }
        if current.agent.is_none() {
            updated.agent = recorded.agent;
            updated.agent_report_contract = recorded.agent_report_contract;
        }
    } else if compared == Compared::WhatGradingDependsOn {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(&updated).map_err(|e| e.to_string())?;
    write_atomic(&path, &json).map_err(|e| format!("cannot write {}: {e}", path.display()))
}
