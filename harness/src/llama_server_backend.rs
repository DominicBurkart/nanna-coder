use crate::model_gate::ModelBackend;
use crate::podman_backend::container_name;
use crate::sidecar::{CommandRunner, RunOutput};
use async_trait::async_trait;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

pub const MODEL_ENV: &str = "NANNA_LLAMA_SERVER_MODEL";
pub const IMAGE_ENV: &str = "NANNA_LLAMA_SERVER_IMAGE";
pub const VOLUME_ENV: &str = "NANNA_LLAMA_SERVER_VOLUME";
pub const DEVICE_ENV: &str = "NANNA_LLAMA_SERVER_DEVICE";
pub const CONTEXT_ENV: &str = "NANNA_LLAMA_SERVER_CONTEXT";
pub const DEFAULT_IMAGE: &str = "ghcr.io/ggml-org/llama.cpp@sha256:38abdccee32b6b09ddf45e495bca801b187c4d16f2d6e94c309c2df392e98d61";
pub const DEFAULT_VOLUME: &str = "nanna-models";
pub const DEFAULT_DEVICE: &str = "/dev/dri/renderD128";
pub const DEFAULT_CONTEXT: u32 = 262_144;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub model: String,
    pub file: String,
    pub image: String,
    pub volume: String,
    pub device: String,
    pub context: u32,
}

impl Settings {
    /// Read the settings; `None` when no model is assigned to llama-server.
    ///
    /// ```
    /// use nanna::llama_server_backend::Settings;
    ///
    /// let settings = Settings::from_lookup(&|name| {
    ///     (name == "NANNA_LLAMA_SERVER_MODEL").then(|| "nano=nano.gguf".into())
    /// });
    /// assert_eq!(settings.unwrap().unwrap().file, "nano.gguf");
    /// ```
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<OsString>) -> Result<Option<Self>, String> {
        let text = |name: &str| lookup(name).map(|v| v.to_string_lossy().into_owned());
        let Some(assignment) = text(MODEL_ENV) else {
            return Ok(None);
        };
        let (model, file) = assignment
            .split_once('=')
            .filter(|(model, file)| {
                !model.is_empty()
                    && !file.is_empty()
                    && !file.starts_with(['/', '-'])
                    && !file.split('/').any(|part| part == "..")
            })
            .ok_or_else(|| format!("{MODEL_ENV} must be <model name>=<file in the volume>"))?;
        let context = match text(CONTEXT_ENV) {
            None => DEFAULT_CONTEXT,
            Some(value) => value
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("{CONTEXT_ENV} must be a positive number"))?,
        };
        Ok(Some(Self {
            model: model.to_string(),
            file: file.to_string(),
            image: text(IMAGE_ENV).unwrap_or_else(|| DEFAULT_IMAGE.to_string()),
            volume: text(VOLUME_ENV).unwrap_or_else(|| DEFAULT_VOLUME.to_string()),
            device: text(DEVICE_ENV).unwrap_or_else(|| DEFAULT_DEVICE.to_string()),
            context,
        }))
    }
}

#[async_trait]
pub trait ReadyProbe: Send + Sync {
    async fn ready(&self, base_url: &str) -> bool;
}

#[derive(Debug, Default, Clone)]
pub struct HealthProbe {
    client: reqwest::Client,
}

#[async_trait]
impl ReadyProbe for HealthProbe {
    async fn ready(&self, base_url: &str) -> bool {
        self.client
            .get(format!("{base_url}/health"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }
}

pub struct PodmanLlamaServer {
    runner: Arc<dyn CommandRunner>,
    probe: Arc<dyn ReadyProbe>,
    settings: Settings,
    in_flight: Arc<tokio::sync::Mutex<()>>,
}

impl PodmanLlamaServer {
    pub fn new(
        runner: Arc<dyn CommandRunner>,
        probe: Arc<dyn ReadyProbe>,
        settings: Settings,
    ) -> Self {
        Self {
            runner,
            probe,
            settings,
            in_flight: Arc::default(),
        }
    }

    async fn podman(&self, args: &[&str]) -> Result<String, String> {
        self.output(args).await.map(|output| output.stdout)
    }

    async fn output(&self, args: &[&str]) -> Result<RunOutput, String> {
        let runner = self.runner.clone();
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let turn = self.in_flight.clone().lock_owned().await;
        let output = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            runner.run("podman", &args)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("cannot run podman: {e}"))?;
        if output.success {
            Ok(output)
        } else {
            Err(output.stderr.trim().to_string())
        }
    }

    async fn serve(&self, name: &str) -> Result<String, String> {
        let Settings {
            model,
            file,
            image,
            volume,
            device,
            context,
        } = &self.settings;
        let volume = format!("{volume}:/models:ro");
        let file = format!("/models/{file}");
        let context = context.to_string();
        self.podman(&[
            "run",
            "-d",
            "--pull=never",
            "--name",
            name,
            "-p",
            "127.0.0.1::8080",
            "-v",
            &volume,
            "--device",
            device,
            "--group-add",
            "keep-groups",
            "--security-opt",
            "no-new-privileges",
            image,
            "-m",
            &file,
            "--alias",
            model,
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "-c",
            &context,
            "-np",
            "1",
            "--jinja",
            "--fit",
            "off",
            "-ngl",
            "999",
            "-ctk",
            "q8_0",
            "-ctv",
            "q8_0",
        ])
        .await?;
        let published = self.podman(&["port", name, "8080/tcp"]).await?;
        let address = published
            .lines()
            .next()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| format!("{name} published no port"))?;
        let base_url = format!("http://{address}");
        while !self.probe.ready(&base_url).await {
            let running = self
                .podman(&["container", "inspect", "-f", "{{.State.Running}}", name])
                .await;
            if !running.is_ok_and(|r| r.trim() != "false") {
                let logs = self
                    .output(&["logs", "--tail", "20", name])
                    .await
                    .map(|o| format!("{}{}", o.stdout, o.stderr))
                    .unwrap_or_default();
                return Err(format!(
                    "{name} exited before it was ready: {}",
                    logs.trim()
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(format!("{base_url}/v1"))
    }
}

#[async_trait]
impl ModelBackend for PodmanLlamaServer {
    async fn start(&self, model: &str) -> Result<String, String> {
        if model != self.settings.model {
            return Err(format!("llama-server does not serve {model}"));
        }
        let name = container_name(model);
        self.stop(model).await?;
        match self.serve(&name).await {
            Ok(base_url) => Ok(base_url),
            Err(reason) => match self.stop(model).await {
                Ok(()) => Err(reason),
                Err(cleanup) => Err(format!("{reason}; removing {name} also failed: {cleanup}")),
            },
        }
    }

    async fn stop(&self, model: &str) -> Result<(), String> {
        self.podman(&["rm", "-f", "--ignore", &container_name(model)])
            .await
            .map(drop)
    }
}

/// Send one model name to its own backend and every other name to another.
pub struct Routed {
    model: String,
    own: Arc<dyn ModelBackend>,
    rest: Arc<dyn ModelBackend>,
}

impl Routed {
    pub fn new(
        model: impl Into<String>,
        own: Arc<dyn ModelBackend>,
        rest: Arc<dyn ModelBackend>,
    ) -> Self {
        Self {
            model: model.into(),
            own,
            rest,
        }
    }

    fn pick(&self, model: &str) -> &dyn ModelBackend {
        if model == self.model {
            &*self.own
        } else {
            &*self.rest
        }
    }
}

#[async_trait]
impl ModelBackend for Routed {
    async fn start(&self, model: &str) -> Result<String, String> {
        self.pick(model).start(model).await
    }

    async fn stop(&self, model: &str) -> Result<(), String> {
        self.pick(model).stop(model).await
    }
}
