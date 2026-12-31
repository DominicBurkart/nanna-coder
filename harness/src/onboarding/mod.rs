pub mod detect;
pub mod flake_template;
pub mod fullstack;
pub mod profile;

use async_trait::async_trait;
use detect::scan_project;
use flake_template::generate_flake;
use profile::ProjectProfile;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OnboardingError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse error: {0}")]
    ParseError(String),
    #[error("project already has a flake.nix (a missing .devcontainer/ is only added when flake.nix defines devContainerImage)")]
    AlreadyOnboarded,
    #[error("no Cargo.toml found; project is not a pure Cargo project")]
    NotCargoProject,
    #[error("ambiguous build system: BUILD or BUILD.bazel found alongside Cargo.toml")]
    AmbiguousBuildSystem,
    #[error("profile error: {0}")]
    ProfileError(String),
    #[error("image builder error: {0}")]
    ImageBuilder(String),
}

impl From<image_builder::ImageBuilderError> for OnboardingError {
    fn from(e: image_builder::ImageBuilderError) -> Self {
        OnboardingError::ImageBuilder(e.to_string())
    }
}

pub struct OnboardingResult {
    pub profile: ProjectProfile,
    pub flake_content: String,
    pub flake_path: PathBuf,
    pub devcontainer_path: Option<PathBuf>,
}

impl std::fmt::Debug for OnboardingResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnboardingResult")
            .field("project_name", &self.profile.project_name)
            .field("flake_path", &self.flake_path)
            .finish()
    }
}

#[async_trait]
pub trait Onboarder: Send + Sync {
    async fn onboard(&self, source: &Path) -> Result<OnboardingResult, OnboardingError>;
}

pub struct DeterministicOnboarder;

#[async_trait]
impl Onboarder for DeterministicOnboarder {
    async fn onboard(&self, source: &Path) -> Result<OnboardingResult, OnboardingError> {
        let signals = scan_project(source)?;

        let has_devcontainer = source.join(DEVCONTAINER_DIR).symlink_metadata().is_ok();
        let existing_flake = if signals.has_flake_nix {
            let flake = std::fs::read_to_string(source.join("flake.nix"))?;
            if has_devcontainer || !flake.contains("devContainerImage") {
                return Err(OnboardingError::AlreadyOnboarded);
            }
            Some(flake)
        } else {
            None
        };

        if signals.cargo_toml.is_none() {
            return Err(OnboardingError::NotCargoProject);
        }

        if signals.has_build_file {
            return Err(OnboardingError::AmbiguousBuildSystem);
        }

        let profile = signals.to_cargo_profile()?;
        let flake_path = source.join("flake.nix");
        let flake_content = match existing_flake {
            Some(flake) => flake,
            None => {
                let generated = generate_flake(&profile)?;
                std::fs::write(&flake_path, &generated)?;
                generated
            }
        };
        let devcontainer_path = if has_devcontainer {
            None
        } else {
            Some(write_devcontainer(source, &profile.project_name)?)
        };

        Ok(OnboardingResult {
            profile,
            flake_content,
            flake_path,
            devcontainer_path,
        })
    }
}

const DEVCONTAINER_DIR: &str = ".devcontainer";

fn write_devcontainer(source: &Path, project: &str) -> Result<PathBuf, OnboardingError> {
    let directory = source.join(DEVCONTAINER_DIR);
    std::fs::create_dir(&directory)?;
    let path = directory.join("devcontainer.json");
    let name = format!("{project}-dev");
    let config = serde_json::json!({ "name": name, "image": format!("{name}:latest") });
    std::fs::write(&path, format!("{config:#}\n"))?;
    Ok(path)
}

pub async fn ensure_dev_container(
    source: &Path,
    onboarder: &dyn Onboarder,
) -> Result<PathBuf, OnboardingError> {
    if !source.join("flake.nix").exists() {
        onboarder.onboard(source).await?;
    }
    image_builder::build_dev_container(source).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_file(dir: &TempDir, name: &str, content: &str) {
        fs::write(dir.path().join(name), content).unwrap();
    }

    fn minimal_cargo_toml(name: &str) -> String {
        format!(
            r#"
[package]
name = "{}"
version = "0.1.0"
edition = "2021"
"#,
            name
        )
    }

    #[tokio::test]
    async fn deterministic_onboarder_errors_on_missing_cargo_toml() {
        let dir = TempDir::new().unwrap();
        let onboarder = DeterministicOnboarder;
        let err = onboarder.onboard(dir.path()).await.unwrap_err();
        assert!(matches!(err, OnboardingError::NotCargoProject));
    }

    #[tokio::test]
    async fn deterministic_onboarder_errors_when_flake_exists() {
        let dir = TempDir::new().unwrap();
        write_file(&dir, "flake.nix", "{}");
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        let onboarder = DeterministicOnboarder;
        let err = onboarder.onboard(dir.path()).await.unwrap_err();
        assert!(matches!(err, OnboardingError::AlreadyOnboarded));
    }

    #[tokio::test]
    async fn deterministic_onboarder_errors_on_ambiguous_build_system() {
        let dir = TempDir::new().unwrap();
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        write_file(&dir, "BUILD", "");
        let onboarder = DeterministicOnboarder;
        let err = onboarder.onboard(dir.path()).await.unwrap_err();
        assert!(matches!(err, OnboardingError::AmbiguousBuildSystem));
    }

    #[tokio::test]
    async fn deterministic_onboarder_writes_flake_nix() {
        let dir = TempDir::new().unwrap();
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        let onboarder = DeterministicOnboarder;
        let result = onboarder.onboard(dir.path()).await.unwrap();
        assert!(result.flake_path.exists());
        assert!(result.flake_path.ends_with("flake.nix"));
        let written = fs::read_to_string(&result.flake_path).unwrap();
        assert_eq!(written, result.flake_content);
    }

    #[tokio::test]
    async fn ensure_dev_container_skips_onboarding_when_flake_exists() {
        let dir = TempDir::new().unwrap();
        write_file(&dir, "flake.nix", "{}");

        struct NeverOnboarder;
        #[async_trait]
        impl Onboarder for NeverOnboarder {
            async fn onboard(&self, _: &Path) -> Result<OnboardingResult, OnboardingError> {
                panic!("onboard should not be called when flake.nix exists");
            }
        }

        let result = ensure_dev_container(dir.path(), &NeverOnboarder).await;
        assert!(result.is_err());
    }
    fn read_devcontainer(dir: &TempDir) -> serde_json::Value {
        let path = dir.path().join(".devcontainer/devcontainer.json");
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn onboarding_writes_a_dev_container_so_the_repo_opts_in() {
        let dir = TempDir::new().unwrap();
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        let result = DeterministicOnboarder.onboard(dir.path()).await.unwrap();
        assert_eq!(
            result.devcontainer_path,
            Some(dir.path().join(".devcontainer/devcontainer.json"))
        );
        assert_eq!(read_devcontainer(&dir)["image"], "myapp-dev:latest");
        assert_eq!(read_devcontainer(&dir)["name"], "myapp-dev");
    }

    #[tokio::test]
    async fn onboarding_leaves_an_existing_dev_container_alone() {
        let dir = TempDir::new().unwrap();
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        fs::create_dir(dir.path().join(".devcontainer")).unwrap();
        let result = DeterministicOnboarder.onboard(dir.path()).await.unwrap();
        assert_eq!(result.devcontainer_path, None);
        assert!(!dir.path().join(".devcontainer/devcontainer.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn onboarding_does_not_write_through_a_dev_container_symlink() {
        let dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join(".devcontainer")).unwrap();
        let result = DeterministicOnboarder.onboard(dir.path()).await.unwrap();
        assert_eq!(result.devcontainer_path, None);
        assert!(!elsewhere.path().join("devcontainer.json").exists());
    }

    #[tokio::test]
    async fn a_flake_with_a_dev_container_image_gets_only_the_dev_container() {
        let dir = TempDir::new().unwrap();
        let flake = "{ packages.devContainerImage = 1; }";
        write_file(&dir, "flake.nix", flake);
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        let result = DeterministicOnboarder.onboard(dir.path()).await.unwrap();
        assert_eq!(result.flake_content, flake);
        assert_eq!(fs::read_to_string(&result.flake_path).unwrap(), flake);
        assert!(result.devcontainer_path.is_some());
        let again = DeterministicOnboarder
            .onboard(dir.path())
            .await
            .unwrap_err();
        assert!(matches!(again, OnboardingError::AlreadyOnboarded));
    }

    #[tokio::test]
    async fn a_flake_without_a_dev_container_image_is_not_opted_in() {
        let dir = TempDir::new().unwrap();
        write_file(&dir, "flake.nix", "{}");
        write_file(&dir, "Cargo.toml", &minimal_cargo_toml("myapp"));
        let err = DeterministicOnboarder
            .onboard(dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("devContainerImage"), "{err}");
        assert!(!dir.path().join(".devcontainer").exists());
    }
}
