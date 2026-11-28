use super::ModelKey;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::StatusCode;
use std::net::SocketAddr;
use std::time::Duration;

/// Answer of a [`HealthProbe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// The server knows the model.
    Ready,
    /// Not yet, with the reason.
    NotReady(String),
    /// The server answers but does not have the model.
    ModelMissing,
}

/// Asks whether the server at `endpoint` serves `model`.
pub trait HealthProbe: Send + Sync {
    /// Probes once.
    fn probe(&self, endpoint: SocketAddr, model: &ModelKey) -> Readiness;
}

/// [`HealthProbe`] over the ollama HTTP API. Proxy variables are ignored.
///
/// ```
/// use harness::model_lifecycle::{HealthProbe, ModelKey, OllamaProbe, Readiness};
/// use std::net::TcpListener;
/// use std::time::Duration;
///
/// let unused = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
/// let probe = OllamaProbe::new(Duration::from_secs(1));
/// let readiness = probe.probe(unused, &ModelKey::parse("llama3")?);
/// assert!(matches!(readiness, Readiness::NotReady(_)));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone)]
pub struct OllamaProbe {
    request_timeout: Duration,
}

impl OllamaProbe {
    /// A probe that bounds each request by `request_timeout`.
    pub fn new(request_timeout: Duration) -> Self {
        Self { request_timeout }
    }

    fn ask(&self, endpoint: SocketAddr, model: &ModelKey) -> reqwest::Result<Readiness> {
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(self.request_timeout)
            .build()?;
        let tags = client.get(format!("http://{endpoint}/api/tags")).send()?;
        let status = tags.status();
        if status != StatusCode::OK {
            return Ok(Readiness::NotReady(format!("/api/tags answered {status}")));
        }
        tags.bytes()?;
        let show = client
            .post(format!("http://{endpoint}/api/show"))
            .json(&serde_json::json!({ "model": model.as_str() }))
            .send()?;
        match show.status() {
            StatusCode::OK => {
                show.bytes()?;
                Ok(Readiness::Ready)
            }
            StatusCode::NOT_FOUND => Ok(Readiness::ModelMissing),
            status => Ok(Readiness::NotReady(format!("/api/show answered {status}"))),
        }
    }
}

impl HealthProbe for OllamaProbe {
    fn probe(&self, endpoint: SocketAddr, model: &ModelKey) -> Readiness {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("nanna-model-probe".to_string())
                .spawn_scoped(scope, || {
                    self.ask(endpoint, model)
                        .unwrap_or_else(|error| Readiness::NotReady(error.to_string()))
                })
                .map_err(|error| error.to_string())
                .and_then(|probe| {
                    probe
                        .join()
                        .map_err(|_| "the probe thread panicked".to_string())
                })
                .unwrap_or_else(Readiness::NotReady)
        })
    }
}
