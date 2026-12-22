use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::gates::{check_release, Outcome, Runner};
use crate::index::{lookup, wait_until_present, Clock, IndexError, Presence};
use crate::order::{publish_order, OrderError};
use crate::state::{state_path, Phase, State, StateError};
use crate::version::Version;

pub const REMOTE: &str = "origin";
const LICENSES: [&str; 2] = ["LICENSE-MIT", "LICENSE-APACHE"];

pub struct Env<'a> {
    pub runner: &'a dyn Runner,
    pub clock: &'a dyn Clock,
    pub input: &'a mut dyn BufRead,
}

impl<'a> Env<'a> {
    pub fn new(
        runner: &'a dyn Runner,
        clock: &'a dyn Clock,
        input: &'a mut dyn BufRead,
    ) -> Env<'a> {
        Env {
            runner,
            clock,
            input,
        }
    }
}

#[derive(clap::Args)]
pub struct Options {
    pub version: Version,
    #[arg(long, default_value = ".")]
    pub root: PathBuf,
    #[arg(long, default_value = ".")]
    pub checkout: PathBuf,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Order(#[from] OrderError),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} has no usable nanna_commit: {message}")]
    Summary { path: PathBuf, message: String },
    #[error("the state file is for {version} with candidate tag {rc_tag}")]
    OtherRelease { version: Version, rc_tag: String },
    #[error("the release is not approved (phase {0:?})")]
    NotApproved(Phase),
    #[error("release.md changed since approval: approved {approved}, found {found}")]
    Notes { approved: String, found: String },
    #[error("{what} is {found}, but the release candidate is {rc}")]
    Commit {
        what: String,
        found: String,
        rc: String,
    },
    #[error("the checkout has uncommitted files:\n{0}")]
    Dirty(String),
    #[error("`{command}` failed:\n{output}")]
    Command { command: String, output: String },
    #[error("release gates failed")]
    Gates,
    #[error("the package of {name} does not contain {file}")]
    License { name: String, file: String },
    #[error("state.toml lists crates [{state}], the workspace publishes [{workspace}]")]
    Crates { state: String, workspace: String },
    #[error("not confirmed; nothing was published")]
    NotConfirmed,
}

#[derive(Deserialize)]
struct Summary {
    nanna_commit: String,
}

fn read(path: &Path) -> Result<Vec<u8>, PublishError> {
    fs::read(path).map_err(|source| PublishError::Read {
        path: path.to_path_buf(),
        source,
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn same_commit(what: &str, found: &str, rc: &str) -> Result<(), PublishError> {
    if found == rc {
        return Ok(());
    }
    Err(PublishError::Commit {
        what: what.to_string(),
        found: found.to_string(),
        rc: rc.to_string(),
    })
}

struct Release<'a> {
    options: &'a Options,
    runner: &'a dyn Runner,
    state: State,
    directory: PathBuf,
}

impl Release<'_> {
    fn attempt(&self, program: &str, args: &[&str]) -> Outcome {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        self.runner.run(&self.options.checkout, program, &args)
    }

    fn exec(&self, program: &str, args: &[&str]) -> Result<String, PublishError> {
        let outcome = self.attempt(program, args);
        if outcome.success {
            return Ok(outcome.stdout);
        }
        Err(PublishError::Command {
            command: format!("{program} {}", args.join(" ")),
            output: outcome.output.trim_end().to_string(),
        })
    }

    fn resolve(&self, revision: &str) -> Result<String, PublishError> {
        let commit = format!("{revision}^{{commit}}");
        let text = self.exec("git", &["rev-parse", "--verify", &commit])?;
        Ok(text.trim().to_string())
    }

    fn check_checkout(&self) -> Result<(), PublishError> {
        same_commit("HEAD", &self.resolve("HEAD")?, &self.state.rc_commit)?;
        let changes = self.exec(
            "git",
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--",
                ".",
                ":(exclude)releases",
            ],
        )?;
        if changes.trim().is_empty() {
            return Ok(());
        }
        Err(PublishError::Dirty(changes.trim_end().to_string()))
    }

    fn check_notes(&self) -> Result<(), PublishError> {
        let approval = self
            .state
            .approval
            .as_ref()
            .ok_or(PublishError::NotApproved(self.state.phase))?;
        let rc = &self.state.rc_commit;
        same_commit("the approved commit", &approval.rc_commit, rc)?;
        let found = sha256_hex(&read(&self.directory.join("release.md"))?);
        if found == approval.release_md_sha256 {
            return Ok(());
        }
        Err(PublishError::Notes {
            approved: approval.release_md_sha256.clone(),
            found,
        })
    }

    fn check_identity(&self) -> Result<(), PublishError> {
        let rc = &self.state.rc_commit;
        self.check_notes()?;
        let path = self.directory.join("bench").join("summary.json");
        let summary: Summary =
            serde_json::from_slice(&read(&path)?).map_err(|error| PublishError::Summary {
                path: path.clone(),
                message: error.to_string(),
            })?;
        same_commit("the benchmarked commit", &summary.nanna_commit, rc)?;
        let tag = format!("refs/tags/{}", self.state.rc_tag);
        same_commit(&self.state.rc_tag, &self.resolve(&tag)?, rc)?;
        self.check_checkout()
    }

    fn crate_order(&self) -> Result<Vec<String>, PublishError> {
        let metadata = self.exec(
            "cargo",
            &["metadata", "--format-version", "1", "--no-deps", "--locked"],
        )?;
        let order = publish_order(&metadata, &self.options.version.to_string())?;
        let mut sorted = order.clone();
        sorted.sort();
        let listed: Vec<&str> = self.state.crates.keys().map(String::as_str).collect();
        if sorted != listed {
            return Err(PublishError::Crates {
                state: listed.join(", "),
                workspace: sorted.join(", "),
            });
        }
        Ok(order)
    }

    fn check_licenses(&self, order: &[String]) -> Result<(), PublishError> {
        for name in order {
            let files = self.exec("cargo", &["package", "--list", "--locked", "-p", name])?;
            for file in LICENSES {
                if !files.lines().any(|line| line == file) {
                    return Err(PublishError::License {
                        name: name.clone(),
                        file: file.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    fn check_remote_tag(&self, tag: &str) -> Result<(), PublishError> {
        let plain = format!("refs/tags/{tag}");
        let peeled = format!("{plain}^{{}}");
        let listed = self.exec("git", &["ls-remote", REMOTE, &plain, &peeled])?;
        let target = listed
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .max_by_key(|(_, name)| name.len());
        match target {
            Some((commit, _)) => {
                let what = format!("{tag} on {REMOTE}");
                same_commit(&what, commit, &self.state.rc_commit)
            }
            None => Ok(()),
        }
    }

    fn pending(&self, order: &[String]) -> Result<Vec<bool>, PublishError> {
        let version = self.options.version.to_string();
        order
            .iter()
            .map(|name| {
                let found = lookup(self.runner, &self.options.checkout, name, &version)?;
                Ok(found == Presence::Absent)
            })
            .collect()
    }

    fn sign_tag(&self, tag: &str) -> Result<(), PublishError> {
        let reference = format!("refs/tags/{tag}");
        let commit = format!("{reference}^{{commit}}");
        let existing = self.attempt("git", &["rev-parse", "--verify", "--quiet", &commit]);
        let rc = &self.state.rc_commit;
        if !existing.success {
            let message = format!("nanna {}", self.options.version);
            self.exec("git", &["tag", "-s", "-m", &message, tag, rc])?;
        }
        same_commit(tag, &self.resolve(&reference)?, rc)?;
        self.exec("git", &["tag", "-v", tag])?;
        Ok(())
    }

    fn save(&self) -> Result<(), PublishError> {
        let path = state_path(&self.options.root, self.options.version);
        Ok(self.state.save(&path)?)
    }

    fn publish_crate(
        &mut self,
        name: &str,
        clock: &dyn Clock,
        out: &mut dyn Write,
    ) -> Result<(), PublishError> {
        let version = self.options.version.to_string();
        let dir = &self.options.checkout;
        if lookup(self.runner, dir, name, &version)? == Presence::Present {
            let _ = writeln!(out, "{name} {version} is already on crates.io");
        } else {
            self.check_checkout()?;
            let _ = writeln!(out, "publishing {name} {version}");
            self.exec(
                "cargo",
                &["publish", "--locked", "--registry", "crates-io", "-p", name],
            )?;
            wait_until_present(self.runner, clock, dir, name, &version)?;
            let _ = writeln!(out, "{name} {version} is in the index");
        }
        self.state.mark_published(name)?;
        self.save()
    }

    fn announce(&self, tag: &str, out: &mut dyn Write) -> Result<(), PublishError> {
        self.check_notes()?;
        self.exec("git", &["push", REMOTE, &format!("refs/tags/{tag}")])?;
        let _ = writeln!(out, "pushed {tag} to {REMOTE}");
        if self.attempt("gh", &["release", "view", tag]).success {
            let _ = writeln!(out, "the GitHub release {tag} already exists");
            return Ok(());
        }
        let notes = self.directory.join("release.md");
        let notes = std::path::absolute(&notes).unwrap_or(notes);
        let title = format!("nanna {}", self.options.version);
        self.exec(
            "gh",
            &[
                "release",
                "create",
                tag,
                "--verify-tag",
                "--title",
                &title,
                "--notes-file",
                &notes.display().to_string(),
            ],
        )?;
        let _ = writeln!(out, "created the GitHub release {tag}");
        Ok(())
    }
}

pub fn publish(options: &Options, env: &mut Env, out: &mut dyn Write) -> Result<(), PublishError> {
    let version = options.version;
    let state = State::load(&state_path(&options.root, version))?;
    let candidates = format!("{}-rc.", version.tag());
    if state.version != version || !state.rc_tag.starts_with(&candidates) {
        return Err(PublishError::OtherRelease {
            version: state.version,
            rc_tag: state.rc_tag,
        });
    }
    match state.phase {
        Phase::Published => {
            let _ = writeln!(out, "{version} is already published");
            return Ok(());
        }
        Phase::Approved | Phase::Publishing => {}
        other => return Err(PublishError::NotApproved(other)),
    }
    let mut release = Release {
        options,
        runner: env.runner,
        state,
        directory: options.root.join("releases").join(version.to_string()),
    };
    release.check_identity()?;
    if !check_release(env.runner, &options.checkout, out) {
        return Err(PublishError::Gates);
    }
    let order = release.crate_order()?;
    release.check_licenses(&order)?;
    let tag = version.tag();
    release.check_remote_tag(&tag)?;
    release.exec("gh", &["auth", "status"])?;
    let pending = release.pending(&order)?;
    let _ = writeln!(out, "plan for {version} at {}:", release.state.rc_commit);
    for (name, needed) in order.iter().zip(pending) {
        let action = if needed {
            "cargo publish"
        } else {
            "skip, already on crates.io:"
        };
        let _ = writeln!(out, "  {action} {name}");
    }
    let _ = writeln!(out, "  push signed tag {tag} to {REMOTE}");
    let _ = writeln!(out, "  create the GitHub release {tag}");
    if options.dry_run {
        let _ = writeln!(out, "dry run: nothing was tagged, published or released");
        return Ok(());
    }
    release.sign_tag(&tag)?;
    let phrase = format!("publish {version}");
    let _ = writeln!(out, "cargo publish cannot be undone.");
    let _ = writeln!(out, "Type `{phrase}` to continue:");
    let _ = out.flush();
    let mut answer = String::new();
    let read = env.input.read_line(&mut answer);
    if read.is_err() || answer.trim() != phrase {
        return Err(PublishError::NotConfirmed);
    }
    release.check_identity()?;
    if release.state.phase == Phase::Approved {
        release.state.advance(Phase::Publishing)?;
        release.save()?;
    }
    for name in &order {
        release.publish_crate(name, env.clock, out)?;
    }
    release.announce(&tag, out)?;
    release.state.finish()?;
    release.save()?;
    let _ = writeln!(out, "released {version}");
    Ok(())
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
