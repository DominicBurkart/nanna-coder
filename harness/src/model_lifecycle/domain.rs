use super::LifecycleError;
use std::path::{Path, PathBuf};

const DIRECTORY_NAME: &str = "nanna-model-lifecycle";
const SYSTEM_RUNTIME_ROOT: &str = "/run/user";
const CONTAINER_MARKERS: [&str; 2] = ["/run/.containerenv", "/.dockerenv"];
const REMOTE_VARIABLES: [&str; 2] = ["CONTAINER_HOST", "CONTAINER_CONNECTION"];

/// Facts about the host that decide where, and whether, the lock directory may live.
///
/// ```
/// use harness::model_lifecycle::HostFacts;
/// use std::path::Path;
///
/// let host = HostFacts::detect();
/// assert_eq!(host.runtime_root, Path::new("/run/user"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    /// Effective user ID.
    pub euid: u32,
    /// Directory that holds one runtime directory per user.
    pub runtime_root: PathBuf,
    /// Value of `XDG_RUNTIME_DIR`, when set and not empty.
    pub xdg_runtime_dir: Option<PathBuf>,
    /// Value of a remote podman variable, when one is set.
    pub remote_podman: Option<String>,
    /// Whether nanna itself runs inside a container.
    pub containerised: bool,
}

impl HostFacts {
    /// Reads the facts of the current process.
    pub fn detect() -> Self {
        let marked = CONTAINER_MARKERS
            .iter()
            .any(|marker| Path::new(marker).exists());
        Self {
            euid: effective_uid(),
            runtime_root: PathBuf::from(SYSTEM_RUNTIME_ROOT),
            xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            remote_podman: REMOTE_VARIABLES.iter().find_map(|name| {
                std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
            }),
            containerised: marked || std::env::var_os("container").is_some(),
        }
    }
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn effective_uid() -> u32 {
    0
}

fn unusable(path: &Path, reason: impl ToString) -> LifecycleError {
    LifecycleError::LockDirectory {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    }
}

/// A private directory whose lock files decide who holds which model.
///
/// ```
/// # #[cfg(unix)]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use harness::model_lifecycle::LockDomain;
/// use std::os::unix::fs::PermissionsExt;
///
/// let dir = std::env::temp_dir().join(format!("nanna-domain-doc-{}", std::process::id()));
/// std::fs::create_dir_all(&dir)?;
/// std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
/// assert_eq!(LockDomain::open(&dir)?.dir(), dir);
///
/// std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
/// assert!(LockDomain::open(&dir).is_err());
/// std::fs::remove_dir(&dir)?;
/// # Ok(())
/// # }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockDomain {
    dir: PathBuf,
}

impl LockDomain {
    /// Returns `<runtime_root>/<euid>/nanna-model-lifecycle`, creating it with mode 0700.
    ///
    /// There is no fallback directory: every doubt about the host is an error.
    pub fn resolve(host: &HostFacts) -> Result<Self, LifecycleError> {
        let unsupported = |why: &str| Err(LifecycleError::Unsupported(why.to_string()));
        if !cfg!(unix) {
            return unsupported("not a Unix host");
        }
        if host.containerised {
            return unsupported("nanna runs inside a container");
        }
        if host.remote_podman.is_some() {
            return unsupported("a remote podman is configured");
        }
        let user = host.runtime_root.join(host.euid.to_string());
        if host
            .xdg_runtime_dir
            .as_ref()
            .is_some_and(|xdg| *xdg != user)
        {
            return Err(unusable(&user, "XDG_RUNTIME_DIR names another directory"));
        }
        check_owned_directory(&user, host.euid)?;
        let dir = user.join(DIRECTORY_NAME);
        create_private(&dir).map_err(|error| unusable(&dir, error))?;
        Self::open(&dir)
    }

    /// Opens an existing private directory owned by the effective user.
    pub fn open(dir: &Path) -> Result<Self, LifecycleError> {
        let normalised: PathBuf = dir.components().collect();
        if !normalised.is_absolute() {
            return Err(unusable(dir, "the path is not absolute"));
        }
        if normalised.to_str().is_none() {
            return Err(unusable(dir, "the path is not UTF-8"));
        }
        check_private(&normalised)?;
        Ok(Self { dir: normalised })
    }

    /// The directory itself.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn label(&self) -> String {
        self.dir.to_string_lossy().into_owned()
    }

    pub(super) fn file(&self, name: &str, extension: &str) -> PathBuf {
        self.dir.join(format!("{name}.{extension}"))
    }
}

#[cfg(unix)]
fn check_owned_directory(dir: &Path, euid: u32) -> Result<std::fs::Metadata, LifecycleError> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(dir).map_err(|error| unusable(dir, error))?;
    if !metadata.is_dir() {
        return Err(unusable(dir, "not a directory"));
    }
    if metadata.uid() != euid {
        return Err(unusable(dir, "owned by another user"));
    }
    Ok(metadata)
}

#[cfg(unix)]
fn create_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn check_private(dir: &Path) -> Result<(), LifecycleError> {
    use std::os::unix::fs::MetadataExt;
    let metadata = check_owned_directory(dir, effective_uid())?;
    if metadata.mode() & 0o077 != 0 {
        return Err(unusable(dir, "group or other permission bits are set"));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owned_directory(_dir: &Path, _euid: u32) -> Result<(), LifecycleError> {
    Err(LifecycleError::Unsupported("not a Unix host".to_string()))
}

#[cfg(not(unix))]
fn create_private(_dir: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
fn check_private(_dir: &Path) -> Result<(), LifecycleError> {
    Err(LifecycleError::Unsupported("not a Unix host".to_string()))
}
