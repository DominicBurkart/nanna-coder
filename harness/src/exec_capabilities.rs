use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::identity::AgentIdentity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Light,
    Heavy { sandbox_image: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    OfflinePrivateNamespaces,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilitySpec {
    pub name: &'static str,
    pub tools: &'static [&'static str],
    pub toolchain: &'static [&'static str],
    pub isolation: Isolation,
    pub tier: Tier,
    pub workspace_signal: Option<&'static str>,
    pub offline_cargo_home: bool,
}

pub const BUILD: CapabilitySpec = CapabilitySpec {
    name: "build",
    tools: &["cargo_check", "cargo_test", "cargo_build"],
    toolchain: &["cargo", "rustc", "cc"],
    isolation: Isolation::OfflinePrivateNamespaces,
    tier: Tier::Light,
    workspace_signal: Some("Cargo.toml"),
    offline_cargo_home: true,
};

pub const CAPABILITIES: &[CapabilitySpec] = &[BUILD];

pub fn capability_for_tool(tool: &str) -> Option<&'static CapabilitySpec> {
    CAPABILITIES.iter().find(|spec| spec.tools.contains(&tool))
}

pub fn wants_exec_tools(identity: &AgentIdentity) -> bool {
    CAPABILITIES
        .iter()
        .any(|spec| !requested_tools(spec, identity).is_empty())
}

pub fn is_exec_tool(tool: &str) -> bool {
    capability_for_tool(tool).is_some()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsUnavailable {
    pub capability: String,
    pub tools: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct Environment {
    pub path_dirs: Vec<PathBuf>,
    pub cargo_home: Option<PathBuf>,
    pub cargo_home_read_only: bool,
    pub offline: bool,
    pub is_root: bool,
    pub helper: Option<PathBuf>,
    pub isolation: Result<(), String>,
    pub hidden: Vec<PathBuf>,
}

pub const HELPER_NAME: &str = "nanna-sandbox";
pub const DEFAULT_HIDDEN: &[&str] = &["/repos", "/etc/nanna", "/var/lib/nanna"];

impl Environment {
    pub fn detect() -> Self {
        Self::detect_with(|key| std::env::var_os(key))
    }

    fn detect_with(lookup: impl Fn(&str) -> Option<OsString>) -> Self {
        let path_dirs: Vec<PathBuf> = lookup("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let cargo_home = lookup("CARGO_HOME").map(PathBuf::from);
        let cargo_home_read_only = cargo_home.as_deref().is_some_and(mount_is_read_only);
        let offline = lookup("CARGO_NET_OFFLINE").is_some_and(|v| v == "true");
        let is_root = effective_uid_is_root();
        let helper = locate_helper(&path_dirs);
        let hidden = match lookup("NANNA_SANDBOX_HIDE").and_then(|v| v.into_string().ok()) {
            Some(list) => parse_hidden(&list),
            None => DEFAULT_HIDDEN.iter().map(PathBuf::from).collect(),
        };
        let isolation = match &helper {
            Some(helper) => crate::exec_sandbox::probe(helper),
            None => Err(missing_helper_message()),
        };
        Self {
            path_dirs,
            cargo_home,
            cargo_home_read_only,
            offline,
            is_root,
            helper,
            isolation,
            hidden,
        }
    }

    pub fn find_program(&self, name: &str) -> Option<PathBuf> {
        self.path_dirs
            .iter()
            .map(|dir| dir.join(name))
            .find(|candidate| is_executable(candidate))
    }
}

pub(crate) fn parse_hidden(list: &str) -> Vec<PathBuf> {
    let mut hidden = Vec::new();
    for part in list.split(':') {
        if !part.is_empty() {
            hidden.push(PathBuf::from(part));
        }
    }
    hidden
}

pub(crate) fn missing_helper_message() -> String {
    format!("{HELPER_NAME} is not installed next to nanna or on PATH")
}

fn locate_helper(path_dirs: &[PathBuf]) -> Option<PathBuf> {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(HELPER_NAME)));
    sibling
        .into_iter()
        .chain(path_dirs.iter().map(|dir| dir.join(HELPER_NAME)))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn effective_uid_is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn effective_uid_is_root() -> bool {
    false
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(unix)]
pub fn mount_is_read_only(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = blank_statvfs();
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    stat.f_flag & libc::ST_RDONLY != 0
}

#[cfg(unix)]
fn blank_statvfs() -> libc::statvfs {
    unsafe { std::mem::zeroed() }
}

#[cfg(not(unix))]
pub fn mount_is_read_only(_path: &Path) -> bool {
    false
}

pub fn refusal(spec: &CapabilitySpec, workspace_root: &Path, env: &Environment) -> Option<String> {
    refuse(
        &Needs {
            name: spec.name,
            tier: spec.tier,
            workspace_signal: spec.workspace_signal,
            toolchain: spec.toolchain.to_vec(),
            offline_cargo_home: spec.offline_cargo_home,
            isolation: spec.isolation,
        },
        workspace_root,
        env,
    )
}

struct Needs<'a> {
    name: &'a str,
    tier: Tier,
    workspace_signal: Option<&'a str>,
    toolchain: Vec<&'a str>,
    offline_cargo_home: bool,
    isolation: Isolation,
}

fn refuse(needs: &Needs<'_>, workspace_root: &Path, env: &Environment) -> Option<String> {
    if let Tier::Heavy { sandbox_image } = needs.tier {
        return Some(format!(
            "capability {} needs the dedicated sandbox image {sandbox_image}, which the default harness image does not carry",
            needs.name
        ));
    }
    if let Some(signal) = needs.workspace_signal {
        if !workspace_root.join(signal).exists() {
            return Some(format!("the workspace has no {signal}"));
        }
    }
    for program in &needs.toolchain {
        if env.find_program(program).is_none() {
            return Some(format!(
                "toolchain program {program} is not in the harness image"
            ));
        }
    }
    if needs.offline_cargo_home {
        if !env.offline {
            return Some("CARGO_NET_OFFLINE=true is not set for the harness".to_string());
        }
        match &env.cargo_home {
            None => return Some("CARGO_HOME is not set for the harness".to_string()),
            Some(home) if !home.join("config.toml").is_file() => {
                return Some(format!(
                    "CARGO_HOME {} has no config.toml pointing at vendored dependencies",
                    home.display()
                ))
            }
            Some(_) if !env.cargo_home_read_only => {
                return Some("CARGO_HOME is not a read-only mount".to_string())
            }
            Some(_) => {}
        }
    }
    match needs.isolation {
        Isolation::OfflinePrivateNamespaces => {
            if !env.is_root {
                return Some(
                    "the sandbox drops to an unprivileged uid and the harness is not root"
                        .to_string(),
                );
            }
            if let Err(why) = &env.isolation {
                return Some(format!("sandbox isolation is unavailable: {why}"));
            }
        }
    }
    None
}

pub fn requested_tools<'a>(
    spec: &'a CapabilitySpec,
    identity: &AgentIdentity,
) -> Vec<&'a &'static str> {
    let mut requested = Vec::new();
    for tool in spec.tools {
        if identity.scope.tools.iter().any(|p| p.as_str() == *tool) {
            requested.push(tool);
        }
    }
    requested
}

#[derive(Debug, Default)]
pub struct Plan {
    pub granted: Vec<&'static str>,
    pub unavailable: Vec<ToolsUnavailable>,
}

pub fn plan(identity: &AgentIdentity, workspace_root: &Path, env: &Environment) -> Plan {
    let mut plan = Plan::default();
    for spec in CAPABILITIES {
        let requested = requested_tools(spec, identity);
        if requested.is_empty() {
            continue;
        }
        match refusal(spec, workspace_root, env) {
            None => plan.granted.extend(requested.into_iter().copied()),
            Some(reason) => plan.unavailable.push(ToolsUnavailable {
                capability: spec.name.to_string(),
                tools: requested.into_iter().map(|t| t.to_string()).collect(),
                reason,
            }),
        }
    }
    plan
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn identity_with(tools: &str) -> AgentIdentity {
        let src = format!(
            "[identity]\nname = \"card\"\ndescription = \"d\"\nloop = \"inner\"\nmodel = \"m\"\nsystem_prompt = {{ inline = \"p\" }}\n\n[scope]\nrepos = [\"github.com/o/n\"]\npaths = [\"**\"]\nmax_effect = \"workspace\"\ntools = [{tools}]\n\n[limits]\nmax_iterations = 10\nmax_wall_clock_secs = 60\nmax_concurrent = 1\n"
        );
        AgentIdentity::from_toml_str(&src, "agents/card.toml").unwrap()
    }

    pub(crate) fn ready_environment(bin: &Path, home: &Path) -> Environment {
        Environment {
            path_dirs: vec![bin.to_path_buf()],
            cargo_home: Some(home.to_path_buf()),
            cargo_home_read_only: true,
            offline: true,
            is_root: true,
            helper: Some(bin.join(HELPER_NAME)),
            isolation: Ok(()),
            hidden: vec![PathBuf::from("/repos")],
        }
    }

    pub(crate) struct Fixture {
        pub bin: tempfile::TempDir,
        pub home: tempfile::TempDir,
        pub repo: tempfile::TempDir,
    }

    pub(crate) fn fixture() -> Fixture {
        let bin = tempfile::tempdir().unwrap();
        for program in ["cargo", "rustc", "cc"] {
            let path = bin.path().join(program);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), "[net]\noffline = true\n").unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        Fixture { bin, home, repo }
    }

    #[test]
    fn a_card_naming_cargo_tools_exactly_is_granted_them_when_everything_is_in_place() {
        let f = fixture();
        let env = ready_environment(f.bin.path(), f.home.path());
        let identity = identity_with("\"read_file\", \"cargo_check\", \"cargo_test\"");
        let plan = plan(&identity, f.repo.path(), &env);
        assert_eq!(plan.granted, vec!["cargo_check", "cargo_test"]);
        assert!(plan.unavailable.is_empty());
    }

    #[test]
    fn cards_without_the_exact_tool_names_never_receive_exec_tools() {
        let f = fixture();
        let env = ready_environment(f.bin.path(), f.home.path());
        for tools in [
            "\"read_file\", \"search\", \"list_directory\", \"git_diff\"",
            "\"cargo_*\"",
            "\"*\"",
            "\"cargo_[a-z]*\"",
        ] {
            let plan = plan(&identity_with(tools), f.repo.path(), &env);
            assert!(plan.granted.is_empty(), "{tools}");
            assert!(plan.unavailable.is_empty(), "{tools}");
        }
    }

    #[test]
    fn every_missing_prerequisite_refuses_with_a_reason() {
        let f = fixture();
        let identity = identity_with("\"cargo_check\"");
        type Break = Box<dyn Fn(&mut Environment)>;
        let cases: Vec<(&str, Break)> = vec![
            ("CARGO_NET_OFFLINE", Box::new(|e| e.offline = false)),
            ("CARGO_HOME is not set", Box::new(|e| e.cargo_home = None)),
            ("read-only", Box::new(|e| e.cargo_home_read_only = false)),
            ("not root", Box::new(|e| e.is_root = false)),
            (
                "isolation is unavailable",
                Box::new(|e| e.isolation = Err("denied".to_string())),
            ),
            ("toolchain program cargo", Box::new(|e| e.path_dirs.clear())),
        ];
        for (needle, break_it) in cases {
            let mut env = ready_environment(f.bin.path(), f.home.path());
            break_it(&mut env);
            let plan = plan(&identity, f.repo.path(), &env);
            assert!(plan.granted.is_empty(), "{needle}");
            assert_eq!(plan.unavailable.len(), 1, "{needle}");
            assert!(
                plan.unavailable[0].reason.contains(needle),
                "{needle}: {}",
                plan.unavailable[0].reason
            );
            assert_eq!(plan.unavailable[0].tools, vec!["cargo_check"]);
        }
    }

    #[test]
    fn a_workspace_without_cargo_toml_refuses() {
        let f = fixture();
        let env = ready_environment(f.bin.path(), f.home.path());
        let empty = tempfile::tempdir().unwrap();
        let plan = plan(&identity_with("\"cargo_build\""), empty.path(), &env);
        assert!(plan.granted.is_empty());
        assert!(plan.unavailable[0].reason.contains("Cargo.toml"));
    }

    #[test]
    fn a_cargo_home_without_vendored_config_refuses() {
        let f = fixture();
        let env = ready_environment(f.bin.path(), f.home.path());
        std::fs::remove_file(f.home.path().join("config.toml")).unwrap();
        let plan = plan(&identity_with("\"cargo_check\""), f.repo.path(), &env);
        assert!(plan.unavailable[0].reason.contains("config.toml"));
    }

    #[test]
    fn heavy_tier_capabilities_are_refused_by_the_default_image() {
        let f = fixture();
        let env = ready_environment(f.bin.path(), f.home.path());
        let heavy = CapabilitySpec {
            name: "formal",
            tier: Tier::Heavy {
                sandbox_image: "nanna-sandbox-formal",
            },
            ..BUILD
        };
        let reason = refusal(&heavy, f.repo.path(), &env).unwrap();
        assert!(reason.contains("nanna-sandbox-formal"));
    }

    #[test]
    fn the_catalog_maps_each_tool_to_exactly_one_capability() {
        let mut seen = std::collections::HashSet::new();
        for spec in CAPABILITIES {
            for tool in spec.tools {
                assert!(seen.insert(*tool), "{tool} appears twice");
                assert_eq!(capability_for_tool(tool).unwrap().name, spec.name);
            }
        }
        assert!(!is_exec_tool("read_file"));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn off_linux_detect_never_reports_isolation() {
        let env = Environment::detect();
        assert!(env.isolation.is_err());
        let f = fixture();
        let identity = identity_with("\"cargo_check\"");
        let plan = plan(&identity, f.repo.path(), &env);
        assert!(plan.granted.is_empty());
        assert_eq!(plan.unavailable.len(), 1);
    }

    #[test]
    fn detect_reports_what_this_process_has() {
        let env = Environment::detect();
        assert!(!env.path_dirs.is_empty());
    }

    fn lookup_in<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        |key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn an_empty_environment_has_no_programs_and_hides_the_default_directories() {
        let env = Environment::detect_with(lookup_in(&[]));
        assert!(env.path_dirs.is_empty());
        assert_eq!(env.cargo_home, None);
        assert!(!env.offline);
        let defaults: Vec<PathBuf> = DEFAULT_HIDDEN.iter().map(PathBuf::from).collect();
        assert_eq!(env.hidden, defaults);
        assert_eq!(env.helper, None);
        assert!(env.isolation.unwrap_err().contains("is not installed"));
    }

    #[test]
    fn the_hide_list_replaces_the_defaults_and_drops_empty_entries() {
        let vars = [("NANNA_SANDBOX_HIDE", ":/a::/b:")];
        let env = Environment::detect_with(lookup_in(&vars));
        assert_eq!(env.hidden, vec![PathBuf::from("/a"), PathBuf::from("/b")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_helper_on_the_path_is_probed_and_its_refusal_is_the_isolation_verdict() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let helper = bin.path().join(HELPER_NAME);
        let text = "#!/bin/sh\n[ \"$1\" = ready ] && exit 0\necho \"refused $1\" >&2\nexit 1\n";
        std::fs::write(&helper, text).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        while std::process::Command::new(&helper)
            .arg("ready")
            .status()
            .is_err()
        {}
        let path = bin.path().to_str().unwrap();
        let vars = [("PATH", path), ("CARGO_NET_OFFLINE", "true")];
        let env = Environment::detect_with(lookup_in(&vars));
        assert!(env.offline);
        assert_eq!(env.helper, Some(helper));
        assert_eq!(env.isolation, Err("refused selftest".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn a_path_the_system_cannot_name_is_not_a_read_only_mount() {
        assert!(!mount_is_read_only(Path::new("/a\0b")));
    }

    #[test]
    fn a_writable_directory_is_not_a_read_only_mount() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!mount_is_read_only(dir.path()));
        assert!(!mount_is_read_only(Path::new("/definitely/not/here")));
    }

    #[test]
    fn the_hide_list_drops_empty_entries_and_the_missing_helper_has_a_message() {
        assert_eq!(
            parse_hidden("/a::/b:"),
            [PathBuf::from("/a"), PathBuf::from("/b")]
        );
        assert!(parse_hidden("").is_empty());
        assert!(missing_helper_message().contains(HELPER_NAME));
    }
}
