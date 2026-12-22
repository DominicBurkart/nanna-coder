use super::LifecycleError;
use std::collections::BTreeMap;
use std::fmt;

const MAX_NAME_BYTES: usize = 255;
const SLUG_CHARS: usize = 40;
const IMPLIED_PREFIXES: [&str; 2] = ["registry.ollama.ai/", "library/"];
const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// The canonical name of a model: one key means one shared container.
///
/// ```
/// use harness::model_lifecycle::ModelKey;
///
/// let key = ModelKey::parse("registry.ollama.ai/library/Llama3")?;
/// assert_eq!(key.as_str(), "llama3:latest");
/// assert_eq!(key, ModelKey::parse("llama3:latest")?);
/// assert!(ModelKey::parse("../llama3").is_err());
/// # Ok::<(), harness::model_lifecycle::LifecycleError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModelKey {
    canonical: String,
}

impl ModelKey {
    /// Canonicalises a model name, or returns [`LifecycleError::InvalidModel`].
    pub fn parse(name: &str) -> Result<Self, LifecycleError> {
        canonicalise(name)
            .map(|canonical| Self { canonical })
            .map_err(|reason| LifecycleError::InvalidModel(reason.to_string()))
    }

    /// The canonical spelling.
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// The name of this model's container, distinct for distinct keys.
    ///
    /// ```
    /// use harness::model_lifecycle::ModelKey;
    ///
    /// assert_eq!(
    ///     ModelKey::parse("llama3")?.container_name(),
    ///     "nanna-model-llama3-latest-e492b8ebfc957d3bed0cc375e3d7222c"
    /// );
    /// # Ok::<(), harness::model_lifecycle::LifecycleError>(())
    /// ```
    pub fn container_name(&self) -> String {
        let slug: String = self
            .canonical
            .chars()
            .take(SLUG_CHARS)
            .map(|c| match c {
                'a'..='z' | '0'..='9' => c,
                _ => '-',
            })
            .collect();
        let hash = self.canonical.bytes().fold(FNV_OFFSET, |hash, byte| {
            (hash ^ u128::from(byte)).wrapping_mul(FNV_PRIME)
        });
        format!("nanna-model-{slug}-{hash:032x}")
    }
}

fn canonicalise(name: &str) -> Result<String, &'static str> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err("empty or longer than 255 bytes");
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(&byte))
    {
        return Err("only A-Za-z0-9._:/- are allowed");
    }
    let lower = name.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(shorter) = IMPLIED_PREFIXES
        .iter()
        .find_map(|prefix| rest.strip_prefix(prefix))
    {
        rest = shorter;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == ".." || s.starts_with('-'))
    {
        return Err("a segment is empty, `.`, `..` or starts with `-`");
    }
    let Some((last, earlier)) = segments.split_last() else {
        return Err("no segment");
    };
    let tagged = match last.split(':').collect::<Vec<_>>()[..] {
        [_] => false,
        [model, tag] => {
            if model.is_empty() || tag.is_empty() {
                return Err("empty name or tag");
            }
            if model == "." || model == ".." || tag.starts_with('-') {
                return Err("the name is `.` or `..`, or the tag starts with `-`");
            }
            true
        }
        _ => return Err("more than one `:` in the last segment"),
    };
    if earlier.iter().skip(1).any(|s| s.contains(':')) {
        return Err("`:` is only allowed in the first segment and the last");
    }
    if let Some(host) = earlier.first().filter(|s| s.contains(':')) {
        let pieces: Vec<&str> = host.split(':').collect();
        if pieces.len() != 2 || pieces.iter().any(|piece| piece.is_empty()) {
            return Err("the registry segment is not `host:port`");
        }
        if rest.len() != lower.len() {
            return Err("a registry port cannot follow an implied prefix");
        }
    }
    let canonical = if tagged {
        rest.to_string()
    } else {
        format!("{rest}:latest")
    };
    if canonical.len() > MAX_NAME_BYTES {
        return Err("the canonical name is longer than 255 bytes");
    }
    Ok(canonical)
}

impl fmt::Display for ModelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

/// A named podman volume mounted into the model container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedVolume {
    /// Volume name; never a host path.
    pub name: String,
    /// Absolute mount point inside the container.
    pub target: String,
    /// Mount read-only.
    pub read_only: bool,
}

/// What to run to serve one model.
///
/// ```
/// use harness::model_lifecycle::{ModelKey, ModelSpec, NamedVolume};
///
/// let spec = ModelSpec {
///     model: ModelKey::parse("llama3")?,
///     image: "docker.io/ollama/ollama:latest".to_string(),
///     command: vec!["ollama".to_string(), "serve".to_string()],
///     port: 8080,
///     env: [("OLLAMA_HOST".to_string(), "0.0.0.0:8080".to_string())].into(),
///     volumes: vec![NamedVolume {
///         name: "weights".to_string(),
///         target: "/root/.ollama".to_string(),
///         read_only: false,
///     }],
///     devices: Vec::new(),
/// };
/// assert_eq!(spec.model.as_str(), "llama3:latest");
/// # Ok::<(), harness::model_lifecycle::LifecycleError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    /// The model the container serves.
    pub model: ModelKey,
    /// Image that is already present locally.
    pub image: String,
    /// Server argv.
    pub command: Vec<String>,
    /// Port the server listens on inside the container.
    pub port: u16,
    /// Environment of the server. Visible in process listings: no secrets.
    pub env: BTreeMap<String, String>,
    /// Named volumes.
    pub volumes: Vec<NamedVolume>,
    /// Devices passed to `podman run --device`.
    pub devices: Vec<String>,
}
