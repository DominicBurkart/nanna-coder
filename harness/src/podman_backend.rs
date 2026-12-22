use crate::model_gate::ModelBackend;
use crate::sidecar::CommandRunner;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;

pub const OLLAMA_IMAGE_ENV: &str = "NANNA_OLLAMA_IMAGE";
pub const OLLAMA_VOLUME_ENV: &str = "NANNA_OLLAMA_VOLUME";
pub const DEFAULT_OLLAMA_IMAGE: &str = "docker.io/ollama/ollama:latest";
pub const DEFAULT_OLLAMA_VOLUME: &str = "ollama-data";

#[async_trait]
pub trait ModelProbe: Send + Sync {
    async fn reachable(&self, base_url: &str) -> bool;
    async fn has_model(&self, base_url: &str, model: &str) -> Result<bool, String>;
    async fn load(&self, base_url: &str, model: &str) -> Result<(), String>;
}

pub struct PodmanOllama {
    pub runner: Arc<dyn CommandRunner>,
    pub probe: Arc<dyn ModelProbe>,
    pub image: String,
    pub volume: String,
    pub in_flight: Arc<tokio::sync::Mutex<()>>,
}

pub fn container_name(model: &str) -> String {
    let safe: String = model
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("nanna-model-{safe}")
}

impl PodmanOllama {
    async fn podman(&self, args: &[&str]) -> Result<String, String> {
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
            Ok(output.stdout)
        } else {
            Err(output.stderr.trim().to_string())
        }
    }

    pub async fn sweep(&self) -> Result<(), String> {
        let listed = self
            .podman(&["ps", "-aq", "--filter", "name=^nanna-model-"])
            .await?;
        let mut args = vec!["rm", "-f"];
        args.extend(listed.split_whitespace());
        if args.len() > 2 {
            self.podman(&args).await?;
        }
        Ok(())
    }

    async fn serve(&self, name: &str, model: &str) -> Result<String, String> {
        let volume = format!("{}:/root/.ollama", self.volume);
        self.podman(&[
            "run",
            "-d",
            "--rm",
            "--pull=never",
            "--name",
            name,
            "-p",
            "127.0.0.1::11434",
            "-v",
            &volume,
            "-e",
            "OLLAMA_HOST=0.0.0.0",
            "-e",
            "OLLAMA_KEEP_ALIVE=-1",
            &self.image,
        ])
        .await?;
        let published = self.podman(&["port", name, "11434/tcp"]).await?;
        let address = published
            .lines()
            .next()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| format!("{name} published no port"))?;
        let base_url = format!("http://{address}");
        while !self.probe.reachable(&base_url).await {
            self.podman(&["container", "exists", name])
                .await
                .map_err(|_| format!("{name} exited before it was ready"))?;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if !self.probe.has_model(&base_url, model).await? {
            return Err(format!(
                "model {model} is not in volume {volume}; run `podman exec <ollama container> ollama pull {model}` against that volume first",
                volume = self.volume
            ));
        }
        self.probe.load(&base_url, model).await?;
        Ok(base_url)
    }
}

#[async_trait]
impl ModelBackend for PodmanOllama {
    async fn start(&self, model: &str) -> Result<String, String> {
        let name = container_name(model);
        self.stop(model).await?;
        match self.serve(&name, model).await {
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

#[derive(Debug, Default, Clone)]
pub struct HttpProbe {
    client: reqwest::Client,
}

fn tagged(model: &str) -> String {
    if model.contains(':') {
        model.to_string()
    } else {
        format!("{model}:latest")
    }
}

#[async_trait]
impl ModelProbe for HttpProbe {
    async fn reachable(&self, base_url: &str) -> bool {
        self.client
            .get(format!("{base_url}/api/tags"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }

    async fn has_model(&self, base_url: &str, model: &str) -> Result<bool, String> {
        let tags: serde_json::Value = self
            .client
            .get(format!("{base_url}/api/tags"))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let wanted = tagged(model);
        Ok(tags["models"]
            .as_array()
            .is_some_and(|list| list.iter().any(|m| m["name"] == wanted.as_str())))
    }

    async fn load(&self, base_url: &str, model: &str) -> Result<(), String> {
        self.client
            .post(format!("{base_url}/api/generate"))
            .json(&serde_json::json!({ "model": model, "keep_alive": -1, "stream": false }))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map(drop)
            .map_err(|e| e.to_string())
    }
}
