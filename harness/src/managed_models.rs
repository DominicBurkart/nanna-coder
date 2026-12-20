use crate::model_gate::{GateError, ModelGate, ModelPermit, RequestKey, Reservation};
use async_trait::async_trait;
use model::provider::{ModelError, ModelResult};
use model::types::{ChatRequest, ChatResponse, ModelInfo};
use model::ModelProvider;
use std::future::Future;
use std::sync::Arc;

pub type Connect = dyn Fn(&str) -> ModelResult<Arc<dyn ModelProvider>> + Send + Sync;

enum Held {
    Own(ModelPermit),
    Away {
        other: ModelPermit,
        back: Reservation,
    },
    Nothing,
}

struct Slot {
    key: RequestKey,
    home: String,
    held: tokio::sync::Mutex<Held>,
}

tokio::task_local! {
    static SLOT: Arc<Slot>;
}

pub struct ManagedModels {
    gate: ModelGate,
    connect: Box<Connect>,
}

fn now() -> RequestKey {
    RequestKey {
        at: jiff::Timestamp::now(),
        seq: u64::MAX,
    }
}

fn unavailable(error: GateError) -> ModelError {
    ModelError::Unknown {
        message: error.to_string(),
    }
}

impl ManagedModels {
    pub fn new(gate: ModelGate, connect: Box<Connect>) -> Arc<Self> {
        Arc::new(Self { gate, connect })
    }

    pub fn reserve(&self, model: &str, key: RequestKey) -> Reservation {
        self.gate.reserve(model, key)
    }

    pub async fn hold<F: Future>(
        &self,
        permit: ModelPermit,
        key: RequestKey,
        work: F,
    ) -> F::Output {
        let slot = Arc::new(Slot {
            key,
            home: permit.model().to_string(),
            held: tokio::sync::Mutex::new(Held::Own(permit)),
        });
        SLOT.scope(slot, work).await
    }

    pub async fn with_model<F: Future>(
        &self,
        model: &str,
        work: F,
    ) -> Result<F::Output, GateError> {
        if SLOT.try_with(|_| ()).is_ok() {
            self.prepare(model).await?;
            return Ok(work.await);
        }
        let key = now();
        let permit = self.gate.reserve(model, key).admit().await?;
        Ok(self.hold(permit, key, work).await)
    }

    pub async fn prepare(&self, model: &str) -> Result<(), GateError> {
        self.endpoint(model).await.map(drop)
    }

    async fn endpoint(&self, model: &str) -> Result<Option<String>, GateError> {
        let Ok(slot) = SLOT.try_with(Arc::clone) else {
            return Ok(None);
        };
        let mut held = slot.held.lock().await;
        let up = match &*held {
            Held::Own(permit) | Held::Away { other: permit, .. } if permit.model() == model => {
                return Ok(Some(permit.base_url().to_string()));
            }
            _ => std::mem::replace(&mut *held, Held::Nothing),
        };
        *held = match up {
            Held::Own(permit) => {
                let (away, back) = permit.lend(model);
                Held::Away {
                    other: away.admit().await?,
                    back,
                }
            }
            Held::Away { other, back } if model == slot.home => {
                drop(other);
                Held::Own(back.admit().await?)
            }
            Held::Away { other, back } => {
                let next = self.gate.reserve(model, slot.key);
                drop(other);
                Held::Away {
                    other: next.admit().await?,
                    back,
                }
            }
            Held::Nothing => Held::Own(self.gate.reserve(model, slot.key).admit().await?),
        };
        match &*held {
            Held::Own(permit) | Held::Away { other: permit, .. } => {
                Ok(Some(permit.base_url().to_string()))
            }
            Held::Nothing => Ok(None),
        }
    }

    pub async fn shutdown(&self) {
        self.gate.shutdown().await;
    }
}

pub struct GatedProvider {
    models: Arc<ManagedModels>,
}

impl GatedProvider {
    pub fn new(models: Arc<ManagedModels>) -> Self {
        Self { models }
    }

    async fn chat_on_held(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
        let base_url = self
            .models
            .endpoint(&request.model)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| unavailable(GateError::Closed))?;
        (self.models.connect)(&base_url)?.chat(request).await
    }
}

#[async_trait]
impl ModelProvider for GatedProvider {
    async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
        let model = request.model.clone();
        self.models
            .with_model(&model, self.chat_on_held(request))
            .await
            .map_err(unavailable)?
    }

    async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
        Ok(Vec::new())
    }

    async fn health_check(&self) -> ModelResult<()> {
        Ok(())
    }

    fn provider_name(&self) -> &'static str {
        "ollama"
    }
}

pub const MANAGED_MODELS_ENV: &str = "NANNA_MANAGED_MODELS";

/// ```
/// use nanna::managed_models::managed_requested;
/// assert!(managed_requested(Some("1".as_ref())));
/// assert!(!managed_requested(None));
/// ```
pub fn managed_requested(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

pub fn lock_host(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match fs4::FileExt::try_lock(&file) {
        Ok(()) => Ok(file),
        Err(fs4::TryLockError::WouldBlock) => Err(std::io::Error::other(format!(
            "another nanna process already manages model containers (lock {})",
            path.display()
        ))),
        Err(fs4::TryLockError::Error(error)) => Err(error),
    }
}
