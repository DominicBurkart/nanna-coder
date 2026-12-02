mod client;
#[cfg(test)]
mod flow_tests;
mod protocol;
mod server;

pub use client::{call, render, run_command, ClientError};
pub use protocol::{Request, Response, MAX_LINE_BYTES};
pub use server::{handle, serve};

use std::path::PathBuf;

pub const SOCKET_NAME: &str = "artifacts.sock";
pub const SOCKET_DIR: &str = "admin";
pub const FALLBACK_STATE_DIR: &str = "/var/lib/nanna";

pub struct HumanAuthority(());

impl std::fmt::Debug for HumanAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HumanAuthority")
    }
}

#[cfg(test)]
pub(crate) fn test_authority() -> HumanAuthority {
    HumanAuthority(())
}

pub fn parse_state(text: &str) -> Option<crate::artifacts::ArtifactState> {
    serde_json::from_value(serde_json::Value::String(text.to_string())).ok()
}

pub fn default_socket_path(lookup: impl Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(explicit) = lookup("NANNA_ADMIN_SOCKET").filter(|path| !path.is_empty()) {
        return PathBuf::from(explicit);
    }
    let state = lookup("NANNA_STATE_DIR")
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| FALLBACK_STATE_DIR.to_string());
    PathBuf::from(state).join(SOCKET_DIR).join(SOCKET_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_parse_by_their_wire_names_only() {
        use crate::artifacts::ArtifactState;
        assert_eq!(parse_state("escalated"), Some(ArtifactState::Escalated));
        assert_eq!(parse_state("quarantined"), Some(ArtifactState::Quarantined));
        assert_eq!(parse_state("released"), Some(ArtifactState::Released));
        assert_eq!(parse_state("rejected"), Some(ArtifactState::Rejected));
        assert_eq!(parse_state("Escalated"), None);
        assert_eq!(parse_state(""), None);
    }

    #[test]
    fn the_socket_lives_under_the_state_directory_unless_named() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        assert_eq!(
            default_socket_path(env(&[("NANNA_STATE_DIR", "/state")])),
            PathBuf::from("/state/admin/artifacts.sock")
        );
        assert_eq!(
            default_socket_path(env(&[])),
            PathBuf::from("/var/lib/nanna/admin/artifacts.sock")
        );
        assert_eq!(
            default_socket_path(env(&[("NANNA_STATE_DIR", "")])),
            PathBuf::from("/var/lib/nanna/admin/artifacts.sock")
        );
        assert_eq!(
            default_socket_path(env(&[
                ("NANNA_ADMIN_SOCKET", "/run/x.sock"),
                ("NANNA_STATE_DIR", "/state")
            ])),
            PathBuf::from("/run/x.sock")
        );
    }

    #[test]
    fn the_default_socket_is_hidden_from_the_exec_sandbox_in_every_deployment() {
        let hidden = |path: &std::path::Path| {
            crate::exec_capabilities::DEFAULT_HIDDEN
                .iter()
                .any(|dir| path.starts_with(dir))
        };
        assert!(hidden(&default_socket_path(|_| None)));
        let launcher = include_str!("../../../../scripts/lumo-mcp.sh");
        assert!(launcher.contains("SANDBOX_HIDE=\"/repos:$CONFIG_PATH:$STATE_PATH\""));
        assert!(launcher.contains("NANNA_SANDBOX_HIDE=$SANDBOX_HIDE"));
        assert!(launcher.contains("STATE_PATH=/state"));
        assert!(launcher.contains("NANNA_STATE_DIR=\"$STATE_PATH\""));
        let socket = default_socket_path(|key| (key == "NANNA_STATE_DIR").then(|| "/state".into()));
        assert!(socket.starts_with("/state"));
    }
}
