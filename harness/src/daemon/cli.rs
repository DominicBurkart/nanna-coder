use super::config::DaemonConfig;
use super::ensure::{ensure, Ensured, Env};
use super::error::DaemonError;
use super::manage;
use super::proxy::{run_proxy, PodmanConnector, ProxyOptions};
use super::volumes::{self, RepoRef};
use clap::{Args, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

/// Names and locations shared by every `nanna daemon` subcommand. Each flag
/// falls back to an environment variable, then to the default.
#[derive(Args, Debug, Clone, Default)]
pub struct DaemonArgs {
    /// Container name (NANNA_DAEMON_NAME, default nanna-daemon)
    #[arg(long, global = true)]
    pub name: Option<String>,
    /// Harness image (NANNA_HARNESS_IMAGE)
    #[arg(long, global = true)]
    pub image: Option<String>,
    /// Pod to join, or "none" (NANNA_POD, default nanna-coder-pod)
    #[arg(long, global = true)]
    pub pod: Option<String>,
    /// Default model inside the daemon (NANNA_MODEL)
    #[arg(long, global = true)]
    pub model: Option<String>,
    /// State volume (NANNA_STATE_VOLUME, default nanna-state)
    #[arg(long, global = true)]
    pub state_volume: Option<String>,
    /// Identity catalog volume (NANNA_CONFIG_VOLUME, default nanna-config)
    #[arg(long, global = true)]
    pub config_volume: Option<String>,
    /// Offline cargo-home volume (NANNA_CARGO_VOLUME, default nanna-cargo-home)
    #[arg(long, global = true)]
    pub cargo_volume: Option<String>,
    /// Prefix of repository volumes (NANNA_REPO_VOLUME_PREFIX, default nanna-repo-)
    #[arg(long, global = true)]
    pub repo_volume_prefix: Option<String>,
}

impl DaemonArgs {
    pub fn config(&self) -> DaemonConfig {
        let mut config = DaemonConfig::from_env();
        let set = |slot: &mut String, value: &Option<String>| {
            if let Some(value) = value {
                *slot = value.clone();
            }
        };
        set(&mut config.name, &self.name);
        set(&mut config.image, &self.image);
        set(&mut config.model, &self.model);
        set(&mut config.state_volume, &self.state_volume);
        set(&mut config.config_volume, &self.config_volume);
        set(&mut config.cargo_volume, &self.cargo_volume);
        set(&mut config.repo_prefix, &self.repo_volume_prefix);
        if let Some(pod) = &self.pod {
            config.pod = (pod != "none").then(|| pod.clone());
        }
        config
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum DaemonCommand {
    /// Run as a stdio MCP server that proxies to the persistent daemon,
    /// starting it when needed and reconnecting when it restarts. This is the
    /// command an MCP client is configured with.
    Connect {
        /// A label for this client in the daemon's log; not authenticated
        #[arg(long, default_value = "unnamed")]
        client: String,
    },
    /// Ensure the daemon container exists, runs and answers
    Start,
    /// Stop and remove the daemon container; volumes are kept
    Stop,
    /// Replace the container (picks up a new image or new volumes)
    Restart {
        /// Replace it even while tasks are running (they are reported failed)
        #[arg(long)]
        force: bool,
    },
    /// Running state, image freshness, version match, socket and task counts
    Status,
    /// Write a systemd user (Quadlet) unit that owns the daemon; explicit only
    Install {
        /// Also run `loginctl enable-linger` so the daemon survives logout
        #[arg(long)]
        enable_linger: bool,
    },
    /// Remove the Quadlet unit
    Uninstall,
    /// Manage repository volumes
    Repos {
        #[command(subcommand)]
        command: ReposCommand,
    },
    /// Manage the identity catalog volume
    Catalog {
        #[command(subcommand)]
        command: CatalogCommand,
    },
    /// Manage the offline cargo-home volume
    Cargo {
        #[command(subcommand)]
        command: CargoCommand,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ReposCommand {
    /// Print each repository of the catalog, its volume and whether it exists
    List {
        #[arg(long, value_name = "DIR")]
        from: Option<PathBuf>,
    },
    /// Clone missing repository volumes and refresh existing ones (anonymous)
    Sync {
        #[arg(long, value_name = "DIR")]
        from: Option<PathBuf>,
        /// Only this repository name
        #[arg(long)]
        only: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum CatalogCommand {
    /// Copy a directory of identity cards into the config volume
    Install {
        #[arg(long, value_name = "DIR")]
        from: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum CargoCommand {
    /// Vendor the dependencies of the named repositories (default: all)
    Vendor { names: Vec<String> },
}

fn lookup(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn selected(from: Option<PathBuf>, only: Option<&str>) -> Result<Vec<RepoRef>, DaemonError> {
    let source = volumes::catalog_source(from.as_deref(), &lookup);
    let repos = volumes::catalog_repos(&source)?;
    match only {
        None => Ok(repos),
        Some(name) => {
            let picked: Vec<RepoRef> = repos.into_iter().filter(|r| r.name == name).collect();
            if picked.is_empty() {
                Err(DaemonError::Refused(format!(
                    "no repository named {name} in the identity catalog; run `nanna daemon repos list`"
                )))
            } else {
                Ok(picked)
            }
        }
    }
}

async fn dispatch(env: &Env, command: DaemonCommand) -> Result<i32, DaemonError> {
    match command {
        DaemonCommand::Connect { client } => {
            let connector = Arc::new(PodmanConnector {
                env: env.clone(),
                client,
            });
            match run_proxy(
                connector,
                ProxyOptions::from_env(),
                tokio::io::stdin(),
                tokio::io::stdout(),
            )
            .await
            {
                Ok(()) => Ok(0),
                Err(error) => {
                    eprintln!("nanna daemon connect: {error}");
                    Ok(1)
                }
            }
        }
        DaemonCommand::Start => {
            let how = match ensure(env).await? {
                Ensured::AlreadyRunning => "already running",
                Ensured::Started => "started",
                Ensured::Created => "created and started",
            };
            println!("daemon {}: {how}", env.config.name);
            Ok(0)
        }
        DaemonCommand::Stop => {
            if manage::stop(env).await? {
                println!(
                    "stopped and removed {}; the state volume {} was kept. A task that was running is reported failed (DaemonRestarted) on the next start.",
                    env.config.name, env.config.state_volume
                );
            } else {
                println!("{} does not exist", env.config.name);
            }
            Ok(0)
        }
        DaemonCommand::Restart { force } => {
            manage::restart(env, force).await?;
            println!("daemon {} restarted", env.config.name);
            Ok(0)
        }
        DaemonCommand::Status => {
            let (report, running) = manage::status(env).await?;
            print!("{report}");
            Ok(if running { 0 } else { 1 })
        }
        DaemonCommand::Install { enable_linger } => {
            print!("{}", manage::install(env, enable_linger).await?);
            Ok(0)
        }
        DaemonCommand::Uninstall => {
            if manage::uninstall(env).await? {
                println!("unit removed; the daemon container and volumes were kept or stopped as systemd left them");
            } else {
                println!("no unit is installed");
            }
            Ok(0)
        }
        DaemonCommand::Repos { command } => match command {
            ReposCommand::List { from } => {
                for repo in selected(from, None)? {
                    let volume = env.config.repo_volume(&repo.name);
                    let present = env.podman.volume_exists(&volume).await?;
                    println!(
                        "{}\t{}\t{}\t{}",
                        repo.name,
                        volume,
                        repo.slug,
                        if present { "present" } else { "absent" }
                    );
                }
                Ok(0)
            }
            ReposCommand::Sync { from, only } => {
                let repos = selected(from, only.as_deref())?;
                let (report, failed) = volumes::sync_repos(env, &repos, &lookup).await?;
                print!("{report}");
                Ok(if failed == 0 { 0 } else { 4 })
            }
        },
        DaemonCommand::Catalog { command } => match command {
            CatalogCommand::Install { from } => {
                let source = volumes::catalog_source(from.as_deref(), &lookup);
                print!("{}", volumes::install_catalog(env, &source).await?);
                Ok(0)
            }
        },
        DaemonCommand::Cargo { command } => match command {
            CargoCommand::Vendor { names } => {
                let names = if names.is_empty() {
                    let source = volumes::catalog_source(None, &lookup);
                    volumes::catalog_repos(&source)?
                        .into_iter()
                        .map(|r| r.name)
                        .collect()
                } else {
                    names
                };
                print!("{}", volumes::vendor_cargo(env, &names).await?);
                Ok(0)
            }
        },
    }
}

/// Run a `nanna daemon` subcommand and return its exit code.
pub async fn run(args: &DaemonArgs, command: DaemonCommand) -> i32 {
    let mut env = Env::from_env();
    env.config = args.config();
    match dispatch(&env, command).await {
        Ok(code) => code,
        Err(DaemonError::RuntimeMissing(program)) => {
            eprintln!("{}", DaemonError::RuntimeMissing(program));
            127
        }
        Err(error) => {
            eprintln!("nanna daemon: {error}");
            if matches!(
                error,
                DaemonError::MissingVolume { .. } | DaemonError::MissingPod { .. }
            ) {
                3
            } else if matches!(error, DaemonError::Refused(_)) {
                2
            } else {
                4
            }
        }
    }
}
