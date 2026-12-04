use super::config::{DaemonSpec, UNIT_SERVICE};
use super::ensure::{ensure, probe, Ensured, Env};
use super::error::DaemonError;
use super::podman::ContainerState;
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const TERMINAL: [&str; 3] = ["completed", "failed", "cancelled"];

/// Count the daemon's tasks by wire status through a short attach session.
pub async fn task_counts(env: &Env) -> Result<BTreeMap<String, usize>, DaemonError> {
    let mut command = env
        .podman
        .attach_command(&env.config.name, &env.config.socket, "status");
    command.stderr(Stdio::null());
    let mut child = command.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| DaemonError::Unit("no stdin".into()))?;
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tasks/list\"}\n")
        .await?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| DaemonError::Unit("no stdout".into()))?;
    let mut lines = BufReader::new(stdout).lines();
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .map_err(|_| DaemonError::Unit("the daemon did not list its tasks".into()))??
        .ok_or_else(|| DaemonError::Unit("the daemon closed the connection".into()))?;
    let _ = child.kill().await;
    let value: serde_json::Value = serde_json::from_str(&line)
        .map_err(|e| DaemonError::Unit(format!("unreadable task list: {e}")))?;
    let mut counts = BTreeMap::new();
    for task in value["result"]["tasks"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        let status = task["status"].as_str().unwrap_or("unknown").to_string();
        *counts.entry(status).or_insert(0) += 1;
    }
    Ok(counts)
}

pub fn running_count(counts: &BTreeMap<String, usize>) -> usize {
    counts
        .iter()
        .filter(|(status, _)| !TERMINAL.contains(&status.as_str()))
        .map(|(_, n)| *n)
        .sum()
}

/// Stop and remove the daemon container. Volumes are kept.
pub async fn stop(env: &Env) -> Result<bool, DaemonError> {
    let name = &env.config.name;
    if env.systemd.installed() {
        let _ = env.systemd.run(&["stop", UNIT_SERVICE]).await;
    }
    if env.podman.container_state(name).await? == ContainerState::Absent {
        return Ok(false);
    }
    let _ = env.podman.capture(&["stop", name]).await?;
    env.podman.require(&["rm", "-f", name]).await?;
    Ok(true)
}

/// Replace the container, refusing while tasks run unless `force`.
pub async fn restart(env: &Env, force: bool) -> Result<Ensured, DaemonError> {
    if !force && env.podman.container_state(&env.config.name).await? == ContainerState::Running {
        if let Ok(counts) = task_counts(env).await {
            let running = running_count(&counts);
            if running > 0 {
                return Err(DaemonError::Refused(format!(
                    "{running} task(s) are still running and would be reported failed (DaemonRestarted); wait for them or pass --force"
                )));
            }
        }
    }
    stop(env).await?;
    ensure(env).await
}

/// A human-readable status report and whether the daemon is running.
pub async fn status(env: &Env) -> Result<(String, bool), DaemonError> {
    let name = &env.config.name;
    let mut out = String::new();
    let unit = if env.systemd.installed() {
        "installed"
    } else {
        "not installed"
    };
    out.push_str(&format!("unit: {unit}\n"));
    let cargo = env.podman.volume_exists(&env.config.cargo_volume).await?;
    out.push_str(&format!(
        "cargo-home: {} ({})\n",
        if cargo { "present" } else { "absent" },
        env.config.cargo_volume
    ));
    let state = env.podman.container_state(name).await?;
    match state {
        ContainerState::Absent => {
            out.push_str(&format!("daemon: absent ({name})\n"));
            return Ok((out, false));
        }
        ContainerState::Stopped => {
            out.push_str(&format!(
                "daemon: stopped ({name}); the next connect starts it\n"
            ));
            return Ok((out, false));
        }
        ContainerState::Running => out.push_str(&format!("daemon: running ({name})\n")),
    }
    match super::ensure::check_labels(name, &env.podman.labels(name).await?) {
        Ok(None) => out.push_str("version: matches this client\n"),
        Ok(Some(warning)) => out.push_str(&format!("version: {warning}\n")),
        Err(error) => out.push_str(&format!("version: MISMATCH: {error}\n")),
    }
    let have = env
        .podman
        .capture(&["inspect", "--format", "{{.Image}}", name])
        .await?
        .stdout;
    let want = env
        .podman
        .capture(&["image", "inspect", "--format", "{{.Id}}", &env.config.image])
        .await?;
    if !want.success || want.stdout.is_empty() {
        out.push_str(&format!(
            "image: {have} (current {} not found locally)\n",
            env.config.image
        ));
    } else if want.stdout == have {
        out.push_str(&format!("image: {have} (current)\n"));
    } else {
        out.push_str(&format!(
            "image: STALE: running {have}, {} is now {}; run `nanna daemon restart` when idle\n",
            env.config.image, want.stdout
        ));
    }
    if probe(env, Duration::from_secs(5)).await {
        out.push_str(&format!("socket: answering ({})\n", env.config.socket));
        match task_counts(env).await {
            Ok(counts) if counts.is_empty() => out.push_str("tasks: none\n"),
            Ok(counts) => {
                let text: Vec<String> = counts.iter().map(|(s, n)| format!("{s}={n}")).collect();
                out.push_str(&format!("tasks: {}\n", text.join(" ")));
            }
            Err(error) => out.push_str(&format!("tasks: unavailable ({error})\n")),
        }
    } else {
        out.push_str(&format!("socket: not answering ({})\n", env.config.socket));
    }
    Ok((out, true))
}

async fn current_spec(env: &Env) -> Result<DaemonSpec, DaemonError> {
    let prefix = &env.config.repo_prefix;
    let repos = env
        .podman
        .volumes_with_prefix(prefix)
        .await?
        .into_iter()
        .map(|v| v[prefix.len()..].to_string())
        .collect();
    let cargo = env.podman.volume_exists(&env.config.cargo_volume).await?;
    Ok(DaemonSpec::new(env.config.clone(), repos, cargo))
}

/// Write the Quadlet unit and start it. Only ever called on explicit request.
pub async fn install(env: &Env, enable_linger: bool) -> Result<String, DaemonError> {
    let name = &env.config.name;
    if env.podman.container_state(name).await? != ContainerState::Absent {
        return Err(DaemonError::Refused(format!(
            "the container {name} exists and the unit would conflict with it; run `nanna daemon stop` first (state volumes are kept)"
        )));
    }
    let unit = current_spec(env).await?.quadlet()?;
    env.systemd.write_unit(&unit)?;
    env.systemd.run(&["daemon-reload"]).await?;
    env.systemd.start().await?;
    let mut report = format!("installed {}\n", env.systemd.unit_path().display());
    let user = std::env::var("USER").unwrap_or_default();
    let linger = tokio::process::Command::new("loginctl")
        .args(["show-user", &user, "-P", "Linger"])
        .output()
        .await
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if linger.as_deref() == Some("yes") {
        report.push_str("linger: enabled; the daemon survives logout and reboot\n");
    } else if enable_linger {
        let done = tokio::process::Command::new("loginctl")
            .args(["enable-linger", &user])
            .status()
            .await;
        match done {
            Ok(s) if s.success() => report.push_str("linger: enabled\n"),
            _ => report.push_str("linger: could not be enabled; run `loginctl enable-linger`\n"),
        }
    } else {
        report.push_str("linger: off; run `loginctl enable-linger` (or install again with --enable-linger) so the daemon survives logout\n");
    }
    Ok(report)
}

pub async fn uninstall(env: &Env) -> Result<bool, DaemonError> {
    if !env.systemd.installed() {
        return Ok(false);
    }
    let _ = env.systemd.run(&["stop", UNIT_SERVICE]).await;
    env.systemd.remove_unit()?;
    env.systemd.run(&["daemon-reload"]).await?;
    Ok(true)
}
