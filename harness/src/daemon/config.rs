use std::time::Duration;

pub const WIRE_VERSION: u32 = 1;
pub const VERSION_LABEL: &str = "io.nanna.version";
pub const WIRE_LABEL: &str = "io.nanna.wire";
pub const DEFAULT_SOCKET: &str = "/run/nanna/mcp.sock";
pub const STATE_PATH: &str = "/state";
pub const CONFIG_PATH: &str = "/etc/nanna";
pub const CARGO_PATH: &str = "/cargo";
pub const REPOS_PATH: &str = "/repos";
pub const UNIT_FILE: &str = "nanna-daemon.container";
pub const UNIT_SERVICE: &str = "nanna-daemon.service";
pub const MAX_NAME_LEN: usize = 128;

const PASSTHROUGH_ENV: [&str; 4] = [
    "NANNA_AUDIT_TIMEOUT_SECS",
    "NANNA_MODEL_TIMEOUT_SECS",
    "NANNA_RESULT_RETENTION_DAYS",
    "NANNA_NUM_CTX",
];

/// A configuration value that cannot be placed in a container specification.
///
/// ```
/// use harness::daemon::config::validate_name;
///
/// assert!(validate_name("volume", "nanna-state").is_ok());
/// assert!(validate_name("volume", "/etc").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    #[error("{what} {value:?} is not a plain name (letters, digits, '.', '_' and '-', starting with a letter or digit); host paths are never accepted")]
    BadName { what: &'static str, value: String },
    #[error("the image reference {0:?} is not acceptable")]
    BadImage(String),
    #[error("the environment entry {0:?} is not acceptable")]
    BadEnv(String),
    #[error("the socket path {0:?} must be absolute")]
    BadSocket(String),
}

/// Accept only names that cannot be mistaken for a host path or a flag.
pub fn validate_name(what: &'static str, value: &str) -> Result<(), SpecError> {
    let mut chars = value.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if first_ok && rest_ok && value.len() <= MAX_NAME_LEN {
        Ok(())
    } else {
        Err(SpecError::BadName {
            what,
            value: value.to_string(),
        })
    }
}

fn validate_image(image: &str) -> Result<(), SpecError> {
    let ok = !image.is_empty()
        && !image.starts_with('-')
        && image.len() <= 512
        && image
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':' | '@'));
    if ok {
        Ok(())
    } else {
        Err(SpecError::BadImage(image.to_string()))
    }
}

fn validate_env(key: &str, value: &str) -> Result<(), SpecError> {
    let key_ok = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    let value_ok = !value.contains(['\n', '\r', '\0']);
    if key_ok && value_ok {
        Ok(())
    } else {
        Err(SpecError::BadEnv(key.to_string()))
    }
}

/// Where the daemon lives and what it is called. Every name is overridable so
/// tests can use a unique prefix.
///
/// ```
/// use harness::daemon::DaemonConfig;
///
/// let config = DaemonConfig::from_lookup(&|key| {
///     (key == "NANNA_DAEMON_NAME").then(|| "mine".to_string())
/// });
/// assert_eq!(config.name, "mine");
/// assert_eq!(config.state_volume, "nanna-state");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    pub name: String,
    pub image: String,
    pub pod: Option<String>,
    pub model: String,
    pub state_volume: String,
    pub config_volume: String,
    pub cargo_volume: String,
    pub repo_prefix: String,
    pub socket: String,
    pub extra_env: Vec<(String, String)>,
}

impl DaemonConfig {
    pub fn from_env() -> Self {
        Self::from_lookup(&|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
    }

    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let get = |key: &str, default: &str| lookup(key).unwrap_or_else(|| default.to_string());
        let registry = get("NANNA_REGISTRY", "ghcr.io/dominicburkart/nanna-coder");
        let tag = get("NANNA_TAG", "latest");
        let image = lookup("NANNA_HARNESS_IMAGE").unwrap_or(format!("{registry}/harness:{tag}"));
        let pod = match lookup("NANNA_POD") {
            Some(pod) if pod == "none" => None,
            Some(pod) => Some(pod),
            None => Some("nanna-coder-pod".to_string()),
        };
        let extra_env = PASSTHROUGH_ENV
            .iter()
            .filter_map(|key| lookup(key).map(|value| (key.to_string(), value)))
            .collect();
        Self {
            name: get("NANNA_DAEMON_NAME", "nanna-daemon"),
            image,
            pod,
            model: get("NANNA_MODEL", "gemma4:e4b"),
            state_volume: get("NANNA_STATE_VOLUME", "nanna-state"),
            config_volume: get("NANNA_CONFIG_VOLUME", "nanna-config"),
            cargo_volume: get("NANNA_CARGO_VOLUME", "nanna-cargo-home"),
            repo_prefix: get("NANNA_REPO_VOLUME_PREFIX", "nanna-repo-"),
            socket: get("NANNA_DAEMON_SOCKET", DEFAULT_SOCKET),
            extra_env,
        }
    }

    pub fn repo_volume(&self, repo: &str) -> String {
        format!("{}{}", self.repo_prefix, repo)
    }
}

/// Timeouts, each overridable by an environment variable.
///
/// ```
/// use harness::daemon::config::Timeouts;
/// use std::time::Duration;
///
/// let timeouts = Timeouts::from_lookup(&|_| None);
/// assert_eq!(timeouts.ready, Duration::from_secs(30));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeouts {
    pub start: Duration,
    pub ready: Duration,
    pub poll: Duration,
}

impl Timeouts {
    pub fn from_env() -> Self {
        Self::from_lookup(&|key| std::env::var(key).ok())
    }

    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let secs = |key: &str, default: u64| {
            Duration::from_secs(
                lookup(key)
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|v| *v > 0)
                    .unwrap_or(default),
            )
        };
        Self {
            start: secs("NANNA_DAEMON_START_SECS", 60),
            ready: secs("NANNA_DAEMON_WAIT_SECS", 30),
            poll: Duration::from_millis(250),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    volume: String,
    path: String,
    read_only: bool,
}

/// The exact container to run: the single source for both `podman run`
/// arguments and the Quadlet unit, so they cannot drift.
///
/// ```
/// use harness::daemon::{DaemonConfig, DaemonSpec};
///
/// let spec = DaemonSpec::new(DaemonConfig::from_lookup(&|_| None), vec!["demo".into()], false);
/// let args = spec.run_args().unwrap();
/// assert!(args.contains(&"nanna-repo-demo:/repos/demo".to_string()));
/// assert!(!args.iter().any(|a| a == "--privileged" || a == "-p"));
/// ```
#[derive(Debug, Clone)]
pub struct DaemonSpec {
    pub config: DaemonConfig,
    pub repos: Vec<String>,
    pub cargo: bool,
}

impl DaemonSpec {
    pub fn new(config: DaemonConfig, repos: Vec<String>, cargo: bool) -> Self {
        Self {
            config,
            repos,
            cargo,
        }
    }

    fn validate(&self) -> Result<(), SpecError> {
        let c = &self.config;
        validate_name("container name", &c.name)?;
        validate_name("state volume", &c.state_volume)?;
        validate_name("config volume", &c.config_volume)?;
        validate_name("cargo volume", &c.cargo_volume)?;
        if let Some(pod) = &c.pod {
            validate_name("pod", pod)?;
        }
        for repo in &self.repos {
            validate_name("repository", repo)?;
            validate_name("repository volume", &c.repo_volume(repo))?;
        }
        validate_image(&c.image)?;
        if !c.socket.starts_with('/') || c.socket.contains(['\n', ' ']) {
            return Err(SpecError::BadSocket(c.socket.clone()));
        }
        if c.model.is_empty() || c.model.starts_with('-') || c.model.contains(['\n', '\0']) {
            return Err(SpecError::BadEnv("model".to_string()));
        }
        for (key, value) in self.env() {
            validate_env(&key, &value)?;
        }
        Ok(())
    }

    fn mounts(&self) -> Vec<Mount> {
        let c = &self.config;
        let mut mounts = vec![
            Mount {
                volume: c.state_volume.clone(),
                path: STATE_PATH.to_string(),
                read_only: false,
            },
            Mount {
                volume: c.config_volume.clone(),
                path: CONFIG_PATH.to_string(),
                read_only: true,
            },
        ];
        for repo in &self.repos {
            mounts.push(Mount {
                volume: c.repo_volume(repo),
                path: format!("{REPOS_PATH}/{repo}"),
                read_only: false,
            });
        }
        if self.cargo {
            mounts.push(Mount {
                volume: c.cargo_volume.clone(),
                path: CARGO_PATH.to_string(),
                read_only: true,
            });
        }
        mounts
    }

    fn env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("NANNA_CONFIG_DIR".to_string(), CONFIG_PATH.to_string()),
            (
                "NANNA_QUEUE_PATH".to_string(),
                format!("{STATE_PATH}/queue.jsonl"),
            ),
            ("NANNA_STATE_DIR".to_string(), STATE_PATH.to_string()),
        ];
        if self.cargo {
            env.push(("CARGO_HOME".to_string(), CARGO_PATH.to_string()));
            env.push(("CARGO_NET_OFFLINE".to_string(), "true".to_string()));
            env.push((
                "NANNA_SANDBOX_HIDE".to_string(),
                format!("{REPOS_PATH}:{CONFIG_PATH}:{STATE_PATH}"),
            ));
        }
        env.extend(self.config.extra_env.iter().cloned());
        env
    }

    fn labels() -> [(String, String); 2] {
        [
            (
                VERSION_LABEL.to_string(),
                env!("CARGO_PKG_VERSION").to_string(),
            ),
            (WIRE_LABEL.to_string(), WIRE_VERSION.to_string()),
        ]
    }

    /// Arguments for `podman`, starting with `run`.
    pub fn run_args(&self) -> Result<Vec<String>, SpecError> {
        self.validate()?;
        let c = &self.config;
        let mut args: Vec<String> = ["run", "-d", "--name", &c.name, "--restart=on-failure:5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(pod) = &c.pod {
            args.push("--pod".to_string());
            args.push(pod.clone());
        }
        for (key, value) in Self::labels() {
            args.push("--label".to_string());
            args.push(format!("{key}={value}"));
        }
        for mount in self.mounts() {
            args.push("-v".to_string());
            let suffix = if mount.read_only { ":ro" } else { "" };
            args.push(format!("{}:{}{}", mount.volume, mount.path, suffix));
        }
        for (key, value) in self.env() {
            args.push("-e".to_string());
            args.push(format!("{key}={value}"));
        }
        args.extend([
            c.image.clone(),
            "/bin/nanna".to_string(),
            "mcp-serve".to_string(),
            "--listen".to_string(),
            c.socket.clone(),
            "--model".to_string(),
            c.model.clone(),
        ]);
        Ok(args)
    }

    /// The Quadlet unit that runs the same container under systemd.
    pub fn quadlet(&self) -> Result<String, SpecError> {
        self.validate()?;
        let c = &self.config;
        let mut unit = String::from("[Unit]\nDescription=Nanna MCP daemon\n\n[Container]\n");
        unit.push_str(&format!("ContainerName={}\nImage={}\n", c.name, c.image));
        if let Some(pod) = &c.pod {
            unit.push_str(&format!("PodmanArgs=--pod {pod}\n"));
        }
        for (key, value) in Self::labels() {
            unit.push_str(&format!("Label={key}={value}\n"));
        }
        for mount in self.mounts() {
            let suffix = if mount.read_only { ":ro" } else { "" };
            unit.push_str(&format!(
                "Volume={}:{}{}\n",
                mount.volume, mount.path, suffix
            ));
        }
        for (key, value) in self.env() {
            unit.push_str(&format!("Environment={key}={value}\n"));
        }
        unit.push_str(&format!(
            "Exec=/bin/nanna mcp-serve --listen {} --model {}\n",
            c.socket, c.model
        ));
        unit.push_str(
            "\n[Service]\nRestart=on-failure\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n",
        );
        Ok(unit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn base() -> DaemonConfig {
        DaemonConfig::from_lookup(&|_| None)
    }

    const FORBIDDEN: [&str; 8] = [
        "-p",
        "--publish",
        "--privileged",
        "--security-opt",
        "--cap-add",
        "--device",
        "--userns",
        "--network=host",
    ];

    fn assert_safe(args: &[String]) {
        for arg in args {
            assert!(!FORBIDDEN.contains(&arg.as_str()), "{arg}");
        }
        for pair in args.windows(2) {
            if pair[0] == "-v" {
                let source = pair[1].split(':').next().unwrap();
                assert!(
                    !source.contains('/') && !source.starts_with('.'),
                    "{}",
                    pair[1]
                );
                for suffix in [":z", ":Z", ":U"] {
                    assert!(!pair[1].ends_with(suffix), "{}", pair[1]);
                }
            }
        }
    }

    #[test]
    fn defaults_name_the_documented_volumes_and_command() {
        let args = DaemonSpec::new(base(), vec![], false).run_args().unwrap();
        assert_eq!(args[0], "run");
        assert!(args.contains(&"nanna-state:/state".to_string()));
        assert!(args.contains(&"nanna-config:/etc/nanna:ro".to_string()));
        assert!(args.windows(2).any(|w| w == ["--pod", "nanna-coder-pod"]));
        assert_eq!(
            &args[args.len() - 6..args.len() - 3],
            ["/bin/nanna", "mcp-serve", "--listen"]
        );
        assert!(args.iter().any(|a| a == "io.nanna.wire=1"));
        assert_safe(&args);
    }

    #[test]
    fn cargo_and_repos_add_their_mounts_and_environment() {
        let args = DaemonSpec::new(base(), vec!["a".into(), "b".into()], true)
            .run_args()
            .unwrap();
        assert!(args.contains(&"nanna-repo-a:/repos/a".to_string()));
        assert!(args.contains(&"nanna-cargo-home:/cargo:ro".to_string()));
        assert!(args.contains(&"CARGO_NET_OFFLINE=true".to_string()));
        assert_safe(&args);
    }

    #[test]
    fn pod_none_leaves_the_pod_out() {
        let config = DaemonConfig::from_lookup(&|k| (k == "NANNA_POD").then(|| "none".into()));
        let args = DaemonSpec::new(config, vec![], false).run_args().unwrap();
        assert!(!args.iter().any(|a| a == "--pod"));
    }

    #[test]
    fn host_paths_and_flags_are_refused() {
        for bad in ["/etc", "../x", "-v", "", "a b", "a:b", "a\nb", ".hidden"] {
            let mut config = base();
            config.state_volume = bad.to_string();
            assert!(
                DaemonSpec::new(config, vec![], false).run_args().is_err(),
                "{bad:?}"
            );
            let mut config = base();
            config.name = bad.to_string();
            assert!(
                DaemonSpec::new(config, vec![], false).quadlet().is_err(),
                "{bad:?}"
            );
            assert!(DaemonSpec::new(base(), vec![bad.to_string()], false)
                .run_args()
                .is_err());
        }
        let mut config = base();
        config.image = "--privileged".into();
        assert!(DaemonSpec::new(config, vec![], false).run_args().is_err());
        let mut config = base();
        config.socket = "run/x".into();
        assert!(DaemonSpec::new(config, vec![], false).run_args().is_err());
    }

    #[test]
    fn quadlet_matches_the_run_spec() {
        let spec = DaemonSpec::new(base(), vec!["r".into()], true);
        let unit = spec.quadlet().unwrap();
        assert!(unit.contains("ContainerName=nanna-daemon"));
        assert!(unit.contains("Volume=nanna-state:/state\n"));
        assert!(unit.contains("Volume=nanna-repo-r:/repos/r\n"));
        assert!(unit.contains("Volume=nanna-cargo-home:/cargo:ro\n"));
        assert!(unit.contains("Label=io.nanna.wire=1"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(
            !unit.contains("Privileged")
                && !unit.contains("PublishPort")
                && !unit.contains("SecurityLabel")
        );
    }

    #[test]
    fn extra_environment_is_passed_through_and_validated() {
        let config =
            DaemonConfig::from_lookup(&|k| (k == "NANNA_NUM_CTX").then(|| "8192".to_string()));
        let args = DaemonSpec::new(config, vec![], false).run_args().unwrap();
        assert!(args.contains(&"NANNA_NUM_CTX=8192".to_string()));
        let config = DaemonConfig::from_lookup(&|k| {
            (k == "NANNA_NUM_CTX").then(|| "1\n--privileged".to_string())
        });
        assert!(DaemonSpec::new(config, vec![], false).run_args().is_err());
    }

    #[test]
    fn timeouts_read_overrides_and_ignore_nonsense() {
        let t = Timeouts::from_lookup(&|k| match k {
            "NANNA_DAEMON_WAIT_SECS" => Some("5".into()),
            "NANNA_DAEMON_START_SECS" => Some("nope".into()),
            _ => None,
        });
        assert_eq!(t.ready, Duration::from_secs(5));
        assert_eq!(t.start, Duration::from_secs(60));
    }

    proptest! {
        #[test]
        fn no_input_produces_an_unsafe_argument_list(
            name in ".{0,20}", volume in ".{0,20}", repo in ".{0,12}", image in ".{0,30}", pod in ".{0,12}"
        ) {
            let mut config = base();
            config.name = name;
            config.state_volume = volume.clone();
            config.config_volume = volume;
            config.image = image;
            config.pod = Some(pod);
            if let Ok(args) = DaemonSpec::new(config, vec![repo], true).run_args() {
                assert_safe(&args);
            }
        }
    }
}
