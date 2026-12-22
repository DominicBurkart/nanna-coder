use super::{
    deadman_script, LifecycleConfig, LifecycleError, LockDomain, ModelSpec, NamedVolume,
    RuntimeError, STATE_DIR,
};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

/// Label that marks a container as created by this module.
pub const MANAGED_LABEL: &str = "nanna.model-lifecycle.managed";
/// Label naming the lock directory that created the container.
pub const DOMAIN_LABEL: &str = "nanna.model-lifecycle.domain";
/// Label naming the canonical model key.
pub const MODEL_LABEL: &str = "nanna.model-lifecycle.model";
/// Label holding the hash of the launch inputs.
pub const SPEC_LABEL: &str = "nanna.model-lifecycle.spec";

const SPEC_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const SPEC_PRIME: u64 = 0x0000_0100_0000_01b3;

/// A validated, fully determined `podman run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Container name.
    pub name: String,
    /// Local image.
    pub image: String,
    /// The four lifecycle labels.
    pub labels: BTreeMap<String, String>,
    /// Container port, published on an ephemeral loopback port.
    pub port: u16,
    /// Server environment.
    pub env: BTreeMap<String, String>,
    /// Named volumes.
    pub volumes: Vec<NamedVolume>,
    /// Devices.
    pub devices: Vec<String>,
    /// Server argv, started by the dead-man switch.
    pub command: Vec<String>,
    /// Limit of the dead-man switch.
    pub heartbeat_ttl: Duration,
    /// Stop timeout of the container.
    pub stop_grace: Duration,
}

impl Launch {
    /// Validates the spec and configuration and derives the name and labels.
    ///
    /// ```
    /// # #[cfg(unix)]
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use harness::model_lifecycle::*;
    /// use std::os::unix::fs::PermissionsExt;
    ///
    /// let dir = std::env::temp_dir().join(format!("nanna-launch-doc-{}", std::process::id()));
    /// std::fs::create_dir_all(&dir)?;
    /// std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    /// let domain = LockDomain::open(&dir)?;
    /// let mut spec = ModelSpec {
    ///     model: ModelKey::parse("llama3")?,
    ///     image: "localhost/server:1".to_string(),
    ///     command: vec!["serve".to_string()],
    ///     port: 8080,
    ///     env: Default::default(),
    ///     volumes: Vec::new(),
    ///     devices: Vec::new(),
    /// };
    /// let launch = Launch::plan(&domain, &spec, &LifecycleConfig::default())?;
    /// assert_eq!(launch.name, spec.model.container_name());
    /// assert_eq!(launch.labels[MODEL_LABEL], "llama3:latest");
    ///
    /// spec.volumes = vec![NamedVolume {
    ///     name: "/run/podman/podman.sock".to_string(),
    ///     target: "/socket".to_string(),
    ///     read_only: true,
    /// }];
    /// assert!(Launch::plan(&domain, &spec, &LifecycleConfig::default()).is_err());
    /// std::fs::remove_dir(&dir)?;
    /// # Ok(())
    /// # }
    /// # #[cfg(not(unix))]
    /// # fn main() {}
    /// ```
    pub fn plan(
        domain: &LockDomain,
        spec: &ModelSpec,
        config: &LifecycleConfig,
    ) -> Result<Self, LifecycleError> {
        config.validate()?;
        validate(spec).map_err(|reason| LifecycleError::InvalidSpec(reason.to_string()))?;
        let labels = [
            (MANAGED_LABEL, "1".to_string()),
            (DOMAIN_LABEL, domain.label()),
            (MODEL_LABEL, spec.model.to_string()),
            (SPEC_LABEL, spec_hash(spec, config)),
        ];
        Ok(Self {
            name: spec.model.container_name(),
            image: spec.image.clone(),
            labels: labels
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
            port: spec.port,
            env: spec.env.clone(),
            volumes: spec.volumes.clone(),
            devices: spec.devices.clone(),
            command: spec.command.clone(),
            heartbeat_ttl: config.heartbeat_ttl,
            stop_grace: config.stop_grace,
        })
    }
}

fn validate(spec: &ModelSpec) -> Result<(), &'static str> {
    let nul = |value: &String| value.contains('\0');
    let option_like =
        |value: &String| value.is_empty() || value.starts_with('-') || value.contains('\0');
    if option_like(&spec.image) {
        return Err("the image is empty, starts with `-` or has a NUL");
    }
    if spec.command.first().is_none_or(String::is_empty) || spec.command.iter().any(nul) {
        return Err("the command or its first argument is empty, or an argument has a NUL");
    }
    if spec.port == 0 {
        return Err("the port is 0");
    }
    if spec
        .env
        .iter()
        .any(|(name, value)| name.is_empty() || name.contains(['=', '\0']) || value.contains('\0'))
    {
        return Err("an environment entry has an empty name, `=` in its name or a NUL");
    }
    for volume in &spec.volumes {
        if !is_volume_name(&volume.name) {
            return Err("a volume name does not match [A-Za-z0-9][A-Za-z0-9_.-]*");
        }
        if !is_volume_target(&volume.target) {
            return Err("a volume target is not an allowed absolute path");
        }
    }
    if spec.devices.iter().any(option_like) {
        return Err("a device is empty, starts with `-` or has a NUL");
    }
    if !spec.devices.iter().all(|device| is_device_target(device)) {
        return Err("a device reaches into the state directory or its path has `..`");
    }
    Ok(())
}

fn is_device_target(device: &str) -> bool {
    let mut parts = device.split(':');
    let host = parts.next().unwrap_or_default();
    let permissions = |part: &&str| !part.is_empty() && part.chars().all(|c| "rwm".contains(c));
    let inside = parts
        .next()
        .filter(|part| !permissions(part) && !path_segments(part).is_empty());
    is_outside_state_dir(&path_segments(inside.unwrap_or(host)))
}

fn is_outside_state_dir(segments: &[&str]) -> bool {
    !segments.contains(&"..") && !segments.starts_with(&path_segments(STATE_DIR))
}

fn is_volume_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn path_segments(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect()
}

fn is_volume_target(target: &str) -> bool {
    if !target.starts_with('/') || target.contains([':', ',', '\0']) {
        return false;
    }
    let segments = path_segments(target);
    !segments.is_empty() && is_outside_state_dir(&segments)
}

struct SpecHasher(u64);

impl SpecHasher {
    fn number(&mut self, number: u64) {
        self.bytes(&number.to_le_bytes());
    }

    fn count(&mut self, count: usize) {
        self.number(u64::try_from(count).unwrap_or(u64::MAX));
    }

    fn text(&mut self, text: &str) {
        self.count(text.len());
        self.bytes(text.as_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(SPEC_PRIME);
        }
    }
}

fn spec_hash(spec: &ModelSpec, config: &LifecycleConfig) -> String {
    let mut hash = SpecHasher(SPEC_OFFSET);
    hash.text(&spec.image);
    hash.count(spec.command.len());
    for argument in &spec.command {
        hash.text(argument);
    }
    hash.number(u64::from(spec.port));
    hash.count(spec.env.len());
    for (name, value) in &spec.env {
        hash.text(name);
        hash.text(value);
    }
    let mut volumes: Vec<(&str, &str, bool)> = spec
        .volumes
        .iter()
        .map(|v| (v.name.as_str(), v.target.as_str(), v.read_only))
        .collect();
    volumes.sort_unstable();
    hash.count(volumes.len());
    for (name, target, read_only) in volumes {
        hash.text(name);
        hash.text(target);
        hash.number(u64::from(read_only));
    }
    let mut devices: Vec<&str> = spec.devices.iter().map(String::as_str).collect();
    devices.sort_unstable();
    hash.count(devices.len());
    for device in devices {
        hash.text(device);
    }
    hash.number(config.heartbeat_ttl.as_secs());
    hash.number(config.stop_grace.as_secs());
    hash.text(deadman_script());
    format!("{:016x}", hash.0)
}

/// State of a container, reduced to what the lifecycle acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerState {
    /// Running.
    Running,
    /// Present but not running.
    Stopped,
    /// Paused.
    Paused,
    /// A status this module does not know.
    Unknown(String),
}

/// What the runtime reports about one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRecord {
    /// Container ID.
    pub id: String,
    /// Container name.
    pub name: String,
    /// State.
    pub state: ContainerState,
    /// All labels.
    pub labels: BTreeMap<String, String>,
    /// Published loopback endpoint, if any.
    pub endpoint: Option<SocketAddr>,
}

/// Reply of one heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heartbeat {
    /// The dead-man switch counts anew.
    Alive,
    /// The dead-man switch already fired.
    Expired,
    /// No running container has that ID.
    Gone,
}

/// The container operations the lifecycle needs. See [`super::PodmanRuntime`].
pub trait ModelRuntime: Send + Sync {
    /// Identifies the local container store.
    fn store_identity(&self) -> Result<String, RuntimeError>;
    /// Looks a container up by name or ID.
    fn inspect(&self, name: &str) -> Result<Option<ContainerRecord>, RuntimeError>;
    /// Names of the containers labelled with a lock directory.
    fn list(&self, domain: &str) -> Result<Vec<String>, RuntimeError>;
    /// Creates and starts a container.
    fn run(&self, launch: &Launch) -> Result<(), RuntimeError>;
    /// Sends one heartbeat.
    fn heartbeat(&self, id: &str) -> Result<Heartbeat, RuntimeError>;
    /// Stops and removes a container; an absent one is a success.
    fn remove(&self, id: &str, grace: Duration) -> Result<(), RuntimeError>;
}
