use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub const MAX_CONTAINERS_ENV: &str = "NANNA_MAX_MODEL_CONTAINERS";
pub const START_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub const STOP_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const STOP_RETRY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequestKey {
    pub at: DateTime<Utc>,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GateError {
    #[error("starting the model container for {model} failed: {reason}")]
    Start { model: String, reason: String },
    #[error("stopping the model container for {model} failed: {reason}")]
    Stop { model: String, reason: String },
    #[error("the model gate is shut down")]
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{MAX_CONTAINERS_ENV} must be a positive whole number, got {0:?}")]
pub struct InvalidLimit(pub String);

#[async_trait]
pub trait ModelBackend: Send + Sync + 'static {
    async fn start(&self, model: &str) -> Result<String, String>;
    async fn stop(&self, model: &str) -> Result<(), String>;
}

/// ```
/// use nanna::model_gate::max_containers_from;
/// assert_eq!(max_containers_from(None).unwrap().get(), 1);
/// ```
pub fn max_containers_from(value: Option<&OsStr>) -> Result<NonZeroUsize, InvalidLimit> {
    match value {
        None => Ok(NonZeroUsize::MIN),
        Some(value) if value.is_empty() => Ok(NonZeroUsize::MIN),
        Some(value) => value
            .to_str()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| InvalidLimit(value.to_string_lossy().into_owned())),
    }
}

type Grant = oneshot::Sender<Result<ModelPermit, GateError>>;
type Sender = mpsc::UnboundedSender<Message>;

enum Message {
    Reserve {
        id: u64,
        key: RequestKey,
        model: String,
    },
    Retry,
    Admit {
        id: u64,
        grant: Grant,
    },
    Cancel {
        id: u64,
    },
    Vacate {
        model: String,
    },
    Settle {
        done: oneshot::Sender<()>,
    },
    Shutdown {
        done: oneshot::Sender<()>,
    },
}

/// ```
/// use nanna::model_gate::{ModelBackend, ModelGate, RequestKey};
/// use std::{num::NonZeroUsize, sync::Arc};
/// struct Local;
/// #[async_trait::async_trait]
/// impl ModelBackend for Local {
///     async fn start(&self, model: &str) -> Result<String, String> {
///         Ok(format!("http://{model}"))
///     }
///     async fn stop(&self, _model: &str) -> Result<(), String> {
///         Ok(())
///     }
/// }
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let gate = ModelGate::new(Arc::new(Local), NonZeroUsize::MIN);
/// let key = RequestKey { at: chrono::Utc::now(), seq: 0 };
/// let permit = gate.reserve("gemma4:e4b", key).admit().await.unwrap();
/// assert_eq!(permit.base_url(), "http://gemma4:e4b");
/// # });
/// ```
#[derive(Clone)]
pub struct ModelGate {
    sender: Sender,
    ids: Arc<AtomicU64>,
}

impl ModelGate {
    pub fn new(backend: Arc<dyn ModelBackend>, cap: NonZeroUsize) -> Self {
        let (sender, inbox) = mpsc::unbounded_channel();
        let actor = Actor {
            backend,
            cap: cap.get(),
            sender: sender.downgrade(),
            ids: Arc::new(AtomicU64::new(0)),
            queue: VecDeque::new(),
            residents: BTreeMap::new(),
            closed: false,
        };
        let ids = actor.ids.clone();
        tokio::spawn(actor.run(inbox));
        Self { sender, ids }
    }

    pub fn reserve(&self, model: &str, key: RequestKey) -> Reservation {
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        let _ = self.sender.send(Message::Reserve {
            id,
            key,
            model: model.to_string(),
        });
        Reservation {
            id,
            gate: self.clone(),
            admitted: false,
        }
    }

    pub async fn settle(&self) {
        let (done, wait) = oneshot::channel();
        let _ = self.sender.send(Message::Settle { done });
        let _ = wait.await;
    }

    pub async fn shutdown(&self) {
        let (done, wait) = oneshot::channel();
        let _ = self.sender.send(Message::Shutdown { done });
        let _ = wait.await;
    }
}

#[must_use]
pub struct Reservation {
    id: u64,
    gate: ModelGate,
    admitted: bool,
}

impl Reservation {
    pub async fn admit(mut self) -> Result<ModelPermit, GateError> {
        let (grant, wait) = oneshot::channel();
        let _ = self.gate.sender.send(Message::Admit { id: self.id, grant });
        let outcome = wait.await.unwrap_or(Err(GateError::Closed));
        self.admitted = true;
        outcome
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.admitted {
            let _ = self.gate.sender.send(Message::Cancel { id: self.id });
        }
    }
}

#[must_use]
pub struct ModelPermit {
    model: String,
    base_url: String,
    key: RequestKey,
    gate: ModelGate,
}

impl ModelPermit {
    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn lend(self, other: &str) -> (Reservation, Reservation) {
        let away = self.gate.reserve(other, self.key);
        let back = self.gate.reserve(&self.model, self.key);
        (away, back)
    }
}

impl std::fmt::Debug for ModelPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelPermit")
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl Drop for ModelPermit {
    fn drop(&mut self) {
        let _ = self.gate.sender.send(Message::Vacate {
            model: std::mem::take(&mut self.model),
        });
    }
}

struct Entry {
    id: u64,
    key: RequestKey,
    model: String,
    grant: Option<Grant>,
}

struct Resident {
    base_url: Option<String>,
    holders: usize,
}

struct Actor {
    backend: Arc<dyn ModelBackend>,
    cap: usize,
    sender: mpsc::WeakUnboundedSender<Message>,
    ids: Arc<AtomicU64>,
    queue: VecDeque<Entry>,
    residents: BTreeMap<String, Resident>,
    closed: bool,
}

impl Actor {
    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Message>) {
        while let Some(message) = inbox.recv().await {
            match message {
                Message::Reserve { id, key, model } => {
                    let entry = Entry {
                        id,
                        key,
                        model,
                        grant: None,
                    };
                    let place = self
                        .queue
                        .partition_point(|e| (e.key, e.id) <= (entry.key, entry.id));
                    self.queue.insert(place, entry);
                }
                Message::Retry => {}
                Message::Admit { id, grant } => {
                    if self.closed {
                        let _ = grant.send(Err(GateError::Closed));
                    } else if let Some(entry) = self.queue.iter_mut().find(|e| e.id == id) {
                        entry.grant = Some(grant);
                    }
                }
                Message::Cancel { id } => self.queue.retain(|e| e.id != id),
                Message::Vacate { model } => {
                    if let Some(resident) = self.residents.get_mut(&model) {
                        resident.holders = resident.holders.saturating_sub(1);
                    }
                }
                Message::Settle { done } => {
                    let _ = done.send(());
                    continue;
                }
                Message::Shutdown { done } => {
                    self.close().await;
                    let _ = done.send(());
                    continue;
                }
            }
            if !self.closed {
                self.serve().await;
                self.reap().await;
            }
        }
        self.close().await;
    }

    async fn serve(&mut self) {
        while self.queue.front().is_some_and(|e| e.grant.is_some()) {
            let model = self.queue[0].model.clone();
            let ready = self.residents.get(&model).map(|r| r.base_url.is_some());
            if ready == Some(true) {
                self.grant_head(model);
                continue;
            }
            let in_the_way = match ready {
                Some(_) => Some(model.clone()),
                None if self.residents.len() < self.cap => None,
                None => match self.idle_models().next() {
                    Some(idle) => Some(idle),
                    None => return,
                },
            };
            match in_the_way {
                Some(victim) => {
                    if let Err(error) = self.stop(&victim).await {
                        self.refuse_head(error);
                        self.retry_later();
                        return;
                    }
                }
                None => self.start(model).await,
            }
        }
    }

    async fn start(&mut self, model: String) {
        let outcome = tokio::time::timeout(START_TIMEOUT, self.backend.start(&model)).await;
        let (base_url, failure) = match outcome {
            Ok(Ok(base_url)) => (Some(base_url), None),
            Ok(Err(reason)) => return self.refuse_head(GateError::Start { model, reason }),
            Err(_) => (None, Some("timed out".to_string())),
        };
        let resident = Resident {
            base_url,
            holders: 0,
        };
        self.residents.insert(model.clone(), resident);
        if let Some(reason) = failure {
            self.refuse_head(GateError::Start {
                model: model.clone(),
                reason,
            });
            if let Err(error) = self.stop(&model).await {
                tracing::error!("{error}");
                self.retry_later();
            }
        }
    }

    fn retry_later(&self) {
        let sender = self.sender.clone();
        tokio::spawn(async move {
            tokio::time::sleep(STOP_RETRY).await;
            if let Some(sender) = sender.upgrade() {
                let _ = sender.send(Message::Retry);
            }
        });
    }

    fn grant_head(&mut self, model: String) {
        let (Some(entry), Some(sender)) = (self.queue.pop_front(), self.sender.upgrade()) else {
            return;
        };
        let (Some(grant), Some(resident)) = (entry.grant, self.residents.get_mut(&model)) else {
            return;
        };
        let Some(base_url) = resident.base_url.clone() else {
            return;
        };
        resident.holders += 1;
        let permit = ModelPermit {
            model,
            base_url,
            key: entry.key,
            gate: ModelGate {
                sender,
                ids: self.ids.clone(),
            },
        };
        let _ = grant.send(Ok(permit));
    }

    fn refuse_head(&mut self, error: GateError) {
        if let Some(grant) = self.queue.pop_front().and_then(|e| e.grant) {
            let _ = grant.send(Err(error));
        }
    }

    fn idle_models(&self) -> impl Iterator<Item = String> + '_ {
        self.residents
            .iter()
            .filter(|(_, r)| r.holders == 0)
            .map(|(model, _)| model.clone())
    }

    async fn reap(&mut self) {
        let unwanted: Vec<String> = self
            .idle_models()
            .filter(|model| !self.queue.iter().any(|e| &e.model == model))
            .collect();
        for model in unwanted {
            if let Err(error) = self.stop(&model).await {
                tracing::error!("{error}");
                self.retry_later();
            }
        }
    }

    async fn stop(&mut self, model: &str) -> Result<(), GateError> {
        tokio::time::timeout(STOP_TIMEOUT, self.backend.stop(model))
            .await
            .unwrap_or_else(|_| Err("timed out".to_string()))
            .map_err(|reason| GateError::Stop {
                model: model.to_string(),
                reason,
            })?;
        self.residents.remove(model);
        Ok(())
    }

    async fn close(&mut self) {
        self.closed = true;
        for entry in self.queue.drain(..) {
            if let Some(grant) = entry.grant {
                let _ = grant.send(Err(GateError::Closed));
            }
        }
        let up: Vec<String> = self.residents.keys().cloned().collect();
        for model in up {
            if let Err(error) = self.stop(&model).await {
                tracing::error!("{error}");
            }
        }
    }
}
