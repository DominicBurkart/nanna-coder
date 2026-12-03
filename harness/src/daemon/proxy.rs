use super::ensure::{ensure, Env};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub const RESERVED_PREFIX: &str = "nanna-proxy/";
pub const LOST_CODE: i64 = -32000;
pub const INCOMPATIBLE_CODE: i64 = -32001;
pub const INVALID_REQUEST_CODE: i64 = -32600;
pub const LOST_MESSAGE: &str =
    "nanna daemon connection was lost; the daemon is being reconnected, retry the call";
pub const MAX_LINE_BYTES: usize = 256 * 1024 * 1024;
const STABLE: Duration = Duration::from_secs(10);

/// What a connector delivers from the daemon side.
#[derive(Debug)]
pub enum LinkEvent {
    Line(Vec<u8>),
    Closed(String),
}

/// A live connection to the daemon: lines in, events out. Dropping the sender
/// half closes the daemon-side stdin; dropping the link tears everything down.
pub struct Link {
    pub tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    pub rx: mpsc::UnboundedReceiver<LinkEvent>,
    pub tasks: Vec<JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Why a connection attempt failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    Retry(String),
    Fatal(String),
}

/// Opens connections to the daemon, starting it first when needed.
#[async_trait]
pub trait Connector: Send + Sync + 'static {
    async fn connect(&self) -> Result<Link, ConnectError>;
}

/// The proxy ended because it cannot continue.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProxyError {
    #[error("{0}")]
    Fatal(String),
    #[error("a client message exceeded {MAX_LINE_BYTES} bytes")]
    LineTooLong,
}

/// Timing knobs; the defaults are the documented ones.
///
/// ```
/// use harness::daemon::proxy::ProxyOptions;
/// use std::time::Duration;
///
/// let options = ProxyOptions::default();
/// assert_eq!(options.queue_window, Duration::from_secs(20));
/// ```
#[derive(Clone)]
pub struct ProxyOptions {
    pub ping_interval: Duration,
    pub ping_timeout: Duration,
    pub queue_window: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    pub tick: Duration,
    pub jump: Duration,
    pub close_grace: Duration,
    pub wall: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

impl Default for ProxyOptions {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(20),
            ping_timeout: Duration::from_secs(10),
            queue_window: Duration::from_secs(20),
            backoff_min: Duration::from_millis(500),
            backoff_max: Duration::from_secs(5),
            tick: Duration::from_secs(1),
            jump: Duration::from_secs(15),
            close_grace: Duration::from_secs(3),
            wall: Arc::new(SystemTime::now),
        }
    }
}

impl ProxyOptions {
    pub fn from_env() -> Self {
        Self::from_lookup(&|key| std::env::var(key).ok())
    }

    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let secs = |key: &str, default: Duration| {
            lookup(key)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| *v > 0.0)
                .map(Duration::from_secs_f64)
                .unwrap_or(default)
        };
        let d = Self::default();
        Self {
            ping_timeout: secs("NANNA_PROXY_PING_TIMEOUT_SECS", d.ping_timeout),
            queue_window: secs("NANNA_PROXY_QUEUE_SECS", d.queue_window),
            ..d
        }
    }
}

enum StdinMsg {
    Line(Vec<u8>),
    Eof,
    TooLong,
}

async fn read_line_capped<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
) -> std::io::Result<Option<bool>> {
    buffer.clear();
    let mut limited = (&mut *reader).take(MAX_LINE_BYTES as u64 + 1);
    let read = limited.read_until(b'\n', buffer).await?;
    if read == 0 {
        return Ok(None);
    }
    Ok(Some(buffer.len() <= MAX_LINE_BYTES))
}

fn spawn_stdin_reader<I: AsyncRead + Unpin + Send + 'static>(
    input: I,
) -> (mpsc::Receiver<StdinMsg>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(64);
    let task = tokio::spawn(async move {
        let mut reader = BufReader::with_capacity(1 << 20, input);
        let mut buffer = Vec::new();
        loop {
            match read_line_capped(&mut reader, &mut buffer).await {
                Ok(Some(true)) => {
                    if tx
                        .send(StdinMsg::Line(std::mem::take(&mut buffer)))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Ok(Some(false)) => {
                    let _ = tx.send(StdinMsg::TooLong).await;
                    return;
                }
                Ok(None) | Err(_) => {
                    let _ = tx.send(StdinMsg::Eof).await;
                    return;
                }
            }
        }
    });
    (rx, task)
}

fn trim_line(mut line: Vec<u8>) -> Vec<u8> {
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    line
}

fn error_response(id: &Value, code: i64, message: &str) -> Value {
    let data = if code == LOST_CODE {
        json!({ "retryable": true })
    } else {
        json!({ "retryable": false })
    };
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}})
}

fn request_id(message: &Value) -> Option<Value> {
    let object = message.as_object()?;
    if object.contains_key("method") {
        object.get("id").cloned()
    } else {
        None
    }
}

fn is_reserved(id: &Value) -> bool {
    id.as_str().is_some_and(|s| s.starts_with(RESERVED_PREFIX))
}

#[derive(PartialEq, Eq)]
enum Phase {
    Connecting,
    Handshaking,
    Connected,
    Closing,
}

struct Queued {
    at: Instant,
    line: Vec<u8>,
    id: Option<Value>,
}

struct Proxy<O, C> {
    out: O,
    connector: Arc<C>,
    options: ProxyOptions,
    phase: Phase,
    link: Option<Link>,
    pending: HashMap<String, Value>,
    queued: Vec<Queued>,
    init_params: Option<Value>,
    init_request: Option<String>,
    protocol: Option<String>,
    initialized_seen: bool,
    handshake_id: Option<String>,
    handshake_deadline: Instant,
    ping: Option<(String, Instant)>,
    ping_seq: u64,
    last_rx: Instant,
    connected_at: Option<Instant>,
    attempt: u32,
    close_deadline: Instant,
    last_wall: SystemTime,
    last_mono: Instant,
    connect_tx: mpsc::UnboundedSender<Result<Link, ConnectError>>,
    output_gone: bool,
    failed: Option<String>,
    answered_fatal: bool,
}

type Exit = Option<Result<(), ProxyError>>;

impl<O: AsyncWrite + Unpin, C: Connector> Proxy<O, C> {
    async fn emit_bytes(&mut self, bytes: &[u8]) {
        let wrote = async {
            self.out.write_all(bytes).await?;
            self.out.write_all(b"\n").await?;
            self.out.flush().await
        }
        .await;
        if wrote.is_err() {
            self.output_gone = true;
        }
    }

    async fn emit(&mut self, value: &Value) {
        let bytes = serde_json::to_vec(value).unwrap_or_default();
        self.emit_bytes(&bytes).await;
    }

    fn start_connect(&mut self, reconnect: bool) {
        self.phase = Phase::Connecting;
        let delay = if reconnect {
            let factor = 1u32 << self.attempt.min(10);
            self.attempt += 1;
            (self.options.backoff_min * factor).min(self.options.backoff_max)
        } else {
            Duration::ZERO
        };
        let connector = Arc::clone(&self.connector);
        let tx = self.connect_tx.clone();
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let _ = tx.send(connector.connect().await);
        });
    }

    fn send(&mut self, line: &[u8]) -> bool {
        match self.link.as_ref().and_then(|l| l.tx.as_ref()) {
            Some(tx) => tx.send(line.to_vec()).is_ok(),
            None => false,
        }
    }

    async fn lose(&mut self, reason: &str) {
        if matches!(self.phase, Phase::Connecting | Phase::Closing) {
            return;
        }
        tracing::warn!(%reason, "daemon connection lost");
        self.link = None;
        self.ping = None;
        self.handshake_id = None;
        if self.connected_at.is_some_and(|at| at.elapsed() >= STABLE) {
            self.attempt = 0;
        }
        self.connected_at = None;
        let pending: Vec<Value> = self.pending.drain().map(|(_, id)| id).collect();
        for id in pending {
            self.emit(&error_response(&id, LOST_CODE, LOST_MESSAGE))
                .await;
        }
        self.start_connect(true);
    }

    async fn forward(&mut self, line: Vec<u8>, message: Option<Value>) {
        if let Some(message) = &message {
            if let Some(id) = request_id(message) {
                let key = id.to_string();
                if message["method"] == "initialize" {
                    self.init_params = Some(message.get("params").cloned().unwrap_or(json!({})));
                    self.init_request = Some(key.clone());
                }
                self.pending.insert(key, id);
            } else if message["method"] == "notifications/initialized" {
                self.initialized_seen = true;
            }
        }
        if !self.send(&line) {
            self.lose("write to the daemon failed").await;
        }
    }

    async fn expire(&mut self, id: Option<Value>) {
        if let Some(id) = id {
            self.emit(&error_response(&id, LOST_CODE, LOST_MESSAGE))
                .await;
        }
    }

    async fn on_stdin(&mut self, line: Vec<u8>) -> Exit {
        let line = trim_line(line);
        if line.is_empty() || self.phase == Phase::Closing {
            return None;
        }
        let message: Option<Value> = serde_json::from_slice(&line).ok();
        let id = message.as_ref().and_then(request_id);
        if let Some(id) = &id {
            if is_reserved(id) {
                let text = format!("ids starting with {RESERVED_PREFIX} are reserved by the proxy");
                self.emit(&error_response(id, INVALID_REQUEST_CODE, &text))
                    .await;
                return None;
            }
        }
        if let Some(reason) = self.failed.clone() {
            if let Some(id) = id {
                self.emit(&error_response(&id, INCOMPATIBLE_CODE, &reason))
                    .await;
                return Some(Err(ProxyError::Fatal(reason)));
            }
            return None;
        }
        if self.phase == Phase::Connected {
            self.forward(line, message).await;
        } else {
            self.queued.push(Queued {
                at: Instant::now(),
                line,
                id,
            });
        }
        None
    }

    fn begin_close(&mut self) -> Exit {
        if let Some(reason) = &self.failed {
            return Some(Err(ProxyError::Fatal(reason.clone())));
        }
        if self.link.is_none() || self.phase == Phase::Connecting {
            return Some(Ok(()));
        }
        self.phase = Phase::Closing;
        self.close_deadline = Instant::now() + self.options.close_grace;
        if let Some(link) = self.link.as_mut() {
            link.tx = None;
        }
        None
    }

    async fn flush_queue(&mut self) {
        let queued = std::mem::take(&mut self.queued);
        let now = Instant::now();
        for entry in queued {
            if now.duration_since(entry.at) > self.options.queue_window {
                self.expire(entry.id).await;
                continue;
            }
            let message = serde_json::from_slice(&entry.line).ok();
            self.forward(entry.line, message).await;
            if self.phase != Phase::Connected {
                break;
            }
        }
    }

    async fn on_connected(&mut self, result: Result<Link, ConnectError>) -> Exit {
        if self.phase != Phase::Connecting {
            return None;
        }
        match result {
            Err(ConnectError::Retry(reason)) => {
                tracing::warn!(%reason, "daemon connection attempt failed; backing off");
                self.start_connect(true);
                None
            }
            Err(ConnectError::Fatal(reason)) => {
                let error = self.fatal(&reason).await;
                self.failed = Some(reason);
                if self.answered_fatal {
                    Some(Err(error))
                } else {
                    None
                }
            }
            Ok(link) => {
                self.link = Some(link);
                self.last_rx = Instant::now();
                self.ping = None;
                match self.init_params.clone() {
                    None => {
                        self.phase = Phase::Connected;
                        self.connected_at = Some(Instant::now());
                        self.flush_queue().await;
                    }
                    Some(params) => {
                        self.ping_seq += 1;
                        let id = format!("{RESERVED_PREFIX}init-{}", self.ping_seq);
                        let request =
                            json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":params});
                        self.phase = Phase::Handshaking;
                        self.handshake_id = Some(id);
                        self.handshake_deadline = Instant::now() + self.options.ping_timeout;
                        let bytes = serde_json::to_vec(&request).unwrap_or_default();
                        if !self.send(&bytes) {
                            self.phase = Phase::Connected;
                            self.lose("handshake write failed").await;
                        }
                    }
                }
                None
            }
        }
    }

    async fn fatal(&mut self, reason: &str) -> ProxyError {
        self.answered_fatal = false;
        let ids: Vec<Value> = self
            .pending
            .drain()
            .map(|(_, id)| id)
            .chain(self.queued.drain(..).filter_map(|q| q.id))
            .collect();
        self.answered_fatal = !ids.is_empty();
        for id in ids {
            self.emit(&error_response(&id, INCOMPATIBLE_CODE, reason))
                .await;
        }
        ProxyError::Fatal(reason.to_string())
    }

    async fn on_handshake_reply(&mut self, message: &Value) -> Exit {
        if message.get("error").is_some() {
            self.phase = Phase::Connected;
            self.lose("the daemon rejected the re-handshake").await;
            return None;
        }
        let protocol = message["result"]["protocolVersion"]
            .as_str()
            .map(str::to_string);
        if let (Some(before), Some(now)) = (&self.protocol, &protocol) {
            if before != now {
                let reason = format!(
                    "the daemon now speaks MCP protocol {now}, but this session negotiated {before}; reconnect the client"
                );
                return Some(Err(self.fatal(&reason).await));
            }
        }
        self.handshake_id = None;
        if self.initialized_seen {
            let note = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
            self.send(note);
        }
        self.phase = Phase::Connected;
        self.connected_at = Some(Instant::now());
        tracing::info!("reconnected to the daemon");
        self.flush_queue().await;
        None
    }

    async fn on_link_line(&mut self, line: Vec<u8>) -> Exit {
        self.last_rx = Instant::now();
        let line = trim_line(line);
        if line.is_empty() {
            return None;
        }
        let message: Option<Value> = serde_json::from_slice(&line).ok();
        if let Some(message) = &message {
            let is_response = message.get("method").is_none() && message.get("id").is_some();
            if is_response {
                let id = &message["id"];
                if is_reserved(id) {
                    let key = id.as_str().unwrap_or_default();
                    if self.handshake_id.as_deref() == Some(key) && self.phase == Phase::Handshaking
                    {
                        return self.on_handshake_reply(message).await;
                    }
                    if self.ping.as_ref().is_some_and(|(p, _)| p == key) {
                        self.ping = None;
                    }
                    return None;
                }
                let key = id.to_string();
                self.pending.remove(&key);
                if self.init_request.as_deref() == Some(key.as_str()) {
                    if let Some(protocol) = message["result"]["protocolVersion"].as_str() {
                        self.protocol = Some(protocol.to_string());
                    }
                }
            }
        }
        if matches!(self.phase, Phase::Connected | Phase::Closing) {
            self.emit_bytes(&line).await;
        }
        None
    }

    async fn on_link_event(&mut self, event: Option<LinkEvent>) -> Exit {
        match event {
            Some(LinkEvent::Line(line)) => self.on_link_line(line).await,
            Some(LinkEvent::Closed(reason)) => {
                if self.phase == Phase::Closing {
                    return Some(Ok(()));
                }
                self.lose(&reason).await;
                None
            }
            None => {
                if self.phase == Phase::Closing {
                    return Some(Ok(()));
                }
                self.lose("the connection task ended").await;
                None
            }
        }
    }

    async fn on_tick(&mut self) -> Exit {
        let now = Instant::now();
        let wall = (self.options.wall)();
        let wall_delta = wall
            .duration_since(self.last_wall)
            .unwrap_or(Duration::ZERO);
        let mono_delta = now.duration_since(self.last_mono);
        self.last_wall = wall;
        self.last_mono = now;
        let jumped = wall_delta.saturating_sub(mono_delta) > self.options.jump;
        match self.phase {
            Phase::Closing if now >= self.close_deadline => return Some(Ok(())),
            Phase::Handshaking if now >= self.handshake_deadline => {
                self.phase = Phase::Connected;
                self.lose("the re-handshake timed out").await;
            }
            Phase::Connected => {
                if let Some((_, sent)) = &self.ping {
                    if now.duration_since(*sent) > self.options.ping_timeout {
                        self.lose("the daemon did not answer a ping").await;
                    }
                } else if jumped || now.duration_since(self.last_rx) >= self.options.ping_interval {
                    self.ping_seq += 1;
                    let id = format!("{RESERVED_PREFIX}ping-{}", self.ping_seq);
                    let ping = json!({"jsonrpc":"2.0","id":id,"method":"ping"});
                    let bytes = serde_json::to_vec(&ping).unwrap_or_default();
                    if self.send(&bytes) {
                        self.ping = Some((id, now));
                    } else {
                        self.lose("write to the daemon failed").await;
                    }
                }
            }
            _ => {}
        }
        if self.phase != Phase::Connected && self.phase != Phase::Closing {
            let queued = std::mem::take(&mut self.queued);
            for entry in queued {
                if now.duration_since(entry.at) > self.options.queue_window {
                    self.expire(entry.id).await;
                } else {
                    self.queued.push(entry);
                }
            }
        }
        None
    }
}

/// Copy newline-delimited JSON-RPC between a client and the daemon, keeping
/// the client's session alive across daemon loss.
///
/// Returns `Ok(())` when the client closes its input (after draining replies)
/// or its output goes away, and an error when no connection can ever succeed.
///
/// ```
/// use harness::daemon::proxy::{run_proxy, ConnectError, Connector, Link, ProxyOptions};
/// use std::sync::Arc;
///
/// struct Never;
/// #[async_trait::async_trait]
/// impl Connector for Never {
///     async fn connect(&self) -> Result<Link, ConnectError> {
///         Err(ConnectError::Fatal("no daemon here".into()))
///     }
/// }
///
/// let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
/// let result = runtime.block_on(async {
///     use tokio::io::AsyncWriteExt;
///     let (mut client, input) = tokio::io::duplex(4096);
///     client
///         .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n")
///         .await
///         .unwrap();
///     run_proxy(Arc::new(Never), ProxyOptions::default(), input, tokio::io::sink()).await
/// });
/// assert!(result.is_err());
/// ```
pub async fn run_proxy<I, O, C>(
    connector: Arc<C>,
    options: ProxyOptions,
    input: I,
    output: O,
) -> Result<(), ProxyError>
where
    I: AsyncRead + Unpin + Send + 'static,
    O: AsyncWrite + Unpin,
    C: Connector,
{
    let (mut stdin_rx, reader) = spawn_stdin_reader(input);
    let (connect_tx, mut connect_rx) = mpsc::unbounded_channel();
    let now = Instant::now();
    let wall = (options.wall)();
    let mut tick = tokio::time::interval(options.tick);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut proxy = Proxy {
        out: output,
        connector,
        options,
        phase: Phase::Connecting,
        link: None,
        pending: HashMap::new(),
        queued: Vec::new(),
        init_params: None,
        init_request: None,
        protocol: None,
        initialized_seen: false,
        handshake_id: None,
        handshake_deadline: now,
        ping: None,
        ping_seq: 0,
        last_rx: now,
        connected_at: None,
        attempt: 0,
        close_deadline: now,
        last_wall: wall,
        last_mono: now,
        connect_tx,
        output_gone: false,
        failed: None,
        answered_fatal: false,
    };
    proxy.start_connect(false);
    let mut stdin_open = true;
    let result = loop {
        let exit: Exit = tokio::select! {
            message = stdin_rx.recv(), if stdin_open => match message {
                Some(StdinMsg::Line(line)) => proxy.on_stdin(line).await,
                Some(StdinMsg::TooLong) => Some(Err(ProxyError::LineTooLong)),
                Some(StdinMsg::Eof) | None => {
                    stdin_open = false;
                    proxy.begin_close()
                }
            },
            event = async {
                match proxy.link.as_mut() {
                    Some(link) => link.rx.recv().await,
                    None => std::future::pending().await,
                }
            } => proxy.on_link_event(event).await,
            connected = connect_rx.recv() => match connected {
                Some(result) => proxy.on_connected(result).await,
                None => None,
            },
            _ = tick.tick() => proxy.on_tick().await,
        };
        if proxy.output_gone {
            break Ok(());
        }
        if let Some(done) = exit {
            break done;
        }
    };
    reader.abort();
    result
}

/// Connects through `podman exec -i <daemon> nanna mcp-attach`, starting the
/// daemon first.
pub struct PodmanConnector {
    pub env: Env,
    pub client: String,
}

#[async_trait]
impl Connector for PodmanConnector {
    async fn connect(&self) -> Result<Link, ConnectError> {
        ensure(&self.env).await.map_err(|error| {
            if error.is_fatal() {
                ConnectError::Fatal(error.to_string())
            } else {
                ConnectError::Retry(error.to_string())
            }
        })?;
        let mut command = self.env.podman.attach_command(
            &self.env.config.name,
            &self.env.config.socket,
            &self.client,
        );
        let mut child = command
            .spawn()
            .map_err(|e| ConnectError::Retry(format!("cannot start the daemon connection: {e}")))?;
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(ConnectError::Retry(
                "no pipes to the daemon connection".into(),
            ));
        };
        let (line_tx, mut line_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(async move {
            while let Some(mut line) = line_rx.recv().await {
                line.push(b'\n');
                if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
                    return;
                }
            }
            let _ = stdin.shutdown().await;
        });
        let errors = tokio::spawn(async move {
            let mut sink = tokio::io::stderr();
            let _ = tokio::io::copy(&mut stderr, &mut sink).await;
        });
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::with_capacity(1 << 20, stdout);
            let mut buffer = Vec::new();
            loop {
                match read_line_capped(&mut lines, &mut buffer).await {
                    Ok(Some(true)) => {
                        let _ = event_tx.send(LinkEvent::Line(std::mem::take(&mut buffer)));
                    }
                    Ok(Some(false)) => {
                        let _ =
                            event_tx.send(LinkEvent::Closed("a daemon reply was too large".into()));
                        break;
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            let status = child.wait().await;
            let _ = event_tx.send(LinkEvent::Closed(format!(
                "the daemon connection ended ({})",
                status
                    .map(|s| s.to_string())
                    .unwrap_or_else(|e| e.to_string())
            )));
        });
        Ok(Link {
            tx: Some(line_tx),
            rx: event_rx,
            tasks: vec![writer, errors, reader],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tokio::io::DuplexStream;

    struct Peer {
        from_proxy: mpsc::UnboundedReceiver<Vec<u8>>,
        to_proxy: mpsc::UnboundedSender<LinkEvent>,
    }

    impl Peer {
        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.from_proxy.recv())
                .await
                .expect("the proxy sent nothing")
                .expect("the proxy closed the link");
            serde_json::from_slice(&line).unwrap()
        }

        fn reply(&self, value: Value) {
            let _ = self
                .to_proxy
                .send(LinkEvent::Line(serde_json::to_vec(&value).unwrap()));
        }

        fn close(&self) {
            let _ = self.to_proxy.send(LinkEvent::Closed("gone".into()));
        }
    }

    fn pair() -> (Link, Peer) {
        let (tx, from_proxy) = mpsc::unbounded_channel();
        let (to_proxy, rx) = mpsc::unbounded_channel();
        (
            Link {
                tx: Some(tx),
                rx,
                tasks: Vec::new(),
            },
            Peer {
                from_proxy,
                to_proxy,
            },
        )
    }

    enum Step {
        Link(Link),
        After(Duration, Link),
        Fail(ConnectError),
    }

    struct Script(Mutex<VecDeque<Step>>);

    #[async_trait]
    impl Connector for Script {
        async fn connect(&self) -> Result<Link, ConnectError> {
            let step = self.0.lock().unwrap().pop_front();
            match step {
                Some(Step::Link(link)) => Ok(link),
                Some(Step::After(delay, link)) => {
                    tokio::time::sleep(delay).await;
                    Ok(link)
                }
                Some(Step::Fail(error)) => Err(error),
                None => std::future::pending().await,
            }
        }
    }

    fn script(steps: Vec<Step>) -> Arc<Script> {
        Arc::new(Script(Mutex::new(steps.into())))
    }

    fn fast() -> ProxyOptions {
        ProxyOptions {
            ping_interval: Duration::from_secs(3600),
            ping_timeout: Duration::from_millis(300),
            queue_window: Duration::from_millis(300),
            backoff_min: Duration::from_millis(5),
            backoff_max: Duration::from_millis(20),
            tick: Duration::from_millis(10),
            jump: Duration::from_secs(15),
            close_grace: Duration::from_millis(500),
            wall: Arc::new(SystemTime::now),
        }
    }

    struct Client {
        input: Option<DuplexStream>,
        output: mpsc::UnboundedReceiver<Vec<u8>>,
        done: JoinHandle<Result<(), ProxyError>>,
    }

    fn start(connector: Arc<Script>, options: ProxyOptions) -> Client {
        let (input, proxy_in) = tokio::io::duplex(1 << 16);
        let (proxy_out, mut reader) = tokio::io::duplex(1 << 16);
        let (tx, output) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(&mut reader);
            let mut buffer = Vec::new();
            while let Ok(n) = lines.read_until(b'\n', &mut buffer).await {
                if n == 0 {
                    break;
                }
                buffer.pop();
                let _ = tx.send(std::mem::take(&mut buffer));
            }
        });
        let done = tokio::spawn(run_proxy(connector, options, proxy_in, proxy_out));
        Client {
            input: Some(input),
            output,
            done,
        }
    }

    impl Client {
        async fn send(&mut self, value: &Value) {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            self.send_raw(&bytes).await;
        }

        async fn send_raw(&mut self, bytes: &[u8]) {
            self.input.as_mut().unwrap().write_all(bytes).await.unwrap();
        }

        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.output.recv())
                .await
                .expect("no output")
                .expect("output closed");
            serde_json::from_slice(&line).unwrap()
        }

        async fn finish(mut self) -> Result<(), ProxyError> {
            self.input = None;
            tokio::time::timeout(Duration::from_secs(10), self.done)
                .await
                .expect("the proxy did not exit")
                .unwrap()
        }
    }

    fn request(id: u64, method: &str) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}})
    }

    fn init_result(id: Value, protocol: &str) -> Value {
        json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":protocol,"serverInfo":{"version":"1"}}})
    }

    async fn handshake(client: &mut Client, peer: &mut Peer) {
        client.send(&request(1, "initialize")).await;
        let seen = peer.next().await;
        assert_eq!(seen["method"], "initialize");
        peer.reply(init_result(json!(1), "2025-11-25"));
        assert_eq!(
            client.next().await["result"]["protocolVersion"],
            "2025-11-25"
        );
    }

    #[tokio::test]
    async fn a_request_and_its_reply_cross_the_proxy_unchanged() {
        let (link, mut peer) = pair();
        let mut client = start(script(vec![Step::Link(link)]), fast());
        handshake(&mut client, &mut peer).await;
        client.send(&request(2, "tools/list")).await;
        assert_eq!(peer.next().await["id"], 2);
        peer.reply(json!({"jsonrpc":"2.0","id":2,"result":{"tools":[]}}));
        assert_eq!(client.next().await["result"]["tools"], json!([]));
    }

    #[tokio::test]
    async fn very_large_messages_survive_in_both_directions() {
        let (link, mut peer) = pair();
        let mut client = start(script(vec![Step::Link(link)]), fast());
        handshake(&mut client, &mut peer).await;
        let big = "x".repeat(20 * 1024 * 1024);
        let sent = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"blob":big}});
        let writer = {
            let mut input = client.input.take().unwrap();
            let bytes = [serde_json::to_vec(&sent).unwrap(), b"\n".to_vec()].concat();
            tokio::spawn(async move {
                input.write_all(&bytes).await.unwrap();
                input
            })
        };
        let seen = peer.next().await;
        assert_eq!(seen["params"]["blob"].as_str().unwrap().len(), big.len());
        client.input = Some(writer.await.unwrap());
        peer.reply(json!({"jsonrpc":"2.0","id":3,"result":{"blob":big}}));
        let reply = client.next().await;
        assert_eq!(reply["result"]["blob"].as_str().unwrap().len(), big.len());
    }

    #[tokio::test]
    async fn partial_lines_wait_and_coalesced_lines_split() {
        let (link, mut peer) = pair();
        let mut client = start(script(vec![Step::Link(link)]), fast());
        handshake(&mut client, &mut peer).await;
        let text = serde_json::to_string(&request(4, "tools/list")).unwrap();
        let (head, tail) = text.split_at(10);
        client.send_raw(head.as_bytes()).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(peer.from_proxy.try_recv().is_err());
        client.send_raw(tail.as_bytes()).await;
        client.send_raw(b"\n").await;
        assert_eq!(peer.next().await["id"], 4);
        let both = format!(
            "{}\n\n{}\n",
            serde_json::to_string(&request(5, "a")).unwrap(),
            serde_json::to_string(&request(6, "b")).unwrap()
        );
        client.send_raw(both.as_bytes()).await;
        assert_eq!(peer.next().await["id"], 5);
        assert_eq!(peer.next().await["id"], 6);
    }

    #[tokio::test]
    async fn unparsable_lines_are_forwarded_for_the_daemon_to_reject() {
        let (link, mut peer) = pair();
        let mut client = start(script(vec![Step::Link(link)]), fast());
        handshake(&mut client, &mut peer).await;
        client.send_raw(b"not json\r\n").await;
        let line = tokio::time::timeout(Duration::from_secs(5), peer.from_proxy.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line, b"not json");
    }

    #[tokio::test]
    async fn a_lost_daemon_errors_in_flight_calls_and_the_handshake_is_invisible() {
        let (first, mut one) = pair();
        let (second, mut two) = pair();
        let mut client = start(script(vec![Step::Link(first), Step::Link(second)]), fast());
        handshake(&mut client, &mut one).await;
        client
            .send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await;
        assert_eq!(one.next().await["method"], "notifications/initialized");
        client.send(&request(7, "tools/call")).await;
        assert_eq!(one.next().await["id"], 7);
        one.close();
        let lost = client.next().await;
        assert_eq!(lost["id"], 7);
        assert_eq!(lost["error"]["code"], LOST_CODE);
        assert_eq!(lost["error"]["data"]["retryable"], true);
        let rehandshake = two.next().await;
        assert_eq!(rehandshake["method"], "initialize");
        let id = rehandshake["id"].as_str().unwrap().to_string();
        assert!(id.starts_with(RESERVED_PREFIX));
        two.reply(init_result(json!(id), "2025-11-25"));
        assert_eq!(two.next().await["method"], "notifications/initialized");
        client.send(&request(8, "tools/list")).await;
        assert_eq!(two.next().await["id"], 8);
        two.reply(json!({"jsonrpc":"2.0","id":8,"result":{}}));
        let next = client.next().await;
        assert_eq!(
            next["id"], 8,
            "the handshake reply must not reach the client: {next}"
        );
    }

    #[tokio::test]
    async fn requests_made_while_reconnecting_are_delivered_afterwards() {
        let (first, mut one) = pair();
        let (second, mut two) = pair();
        let steps = vec![
            Step::Link(first),
            Step::After(Duration::from_millis(100), second),
        ];
        let mut client = start(script(steps), fast());
        handshake(&mut client, &mut one).await;
        one.close();
        tokio::time::sleep(Duration::from_millis(30)).await;
        client.send(&request(9, "tools/list")).await;
        let rehandshake = two.next().await;
        two.reply(init_result(rehandshake["id"].clone(), "2025-11-25"));
        assert_eq!(two.next().await["id"], 9);
    }

    #[tokio::test]
    async fn requests_queued_past_the_window_get_the_lost_error() {
        let (first, mut one) = pair();
        let steps = vec![
            Step::Link(first),
            Step::Fail(ConnectError::Retry("down".into())),
        ];
        let mut client = start(script(steps), fast());
        handshake(&mut client, &mut one).await;
        one.close();
        tokio::time::sleep(Duration::from_millis(30)).await;
        client.send(&request(10, "tools/list")).await;
        let expired = client.next().await;
        assert_eq!(expired["id"], 10);
        assert_eq!(expired["error"]["code"], LOST_CODE);
    }

    #[tokio::test]
    async fn reserved_ids_are_refused_with_invalid_request() {
        let (link, mut peer) = pair();
        let mut client = start(script(vec![Step::Link(link)]), fast());
        handshake(&mut client, &mut peer).await;
        client
            .send(&json!({"jsonrpc":"2.0","id":"nanna-proxy/ping-1","method":"ping"}))
            .await;
        assert_eq!(client.next().await["error"]["code"], INVALID_REQUEST_CODE);
        assert!(peer.from_proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_fatal_connect_answers_the_initialize_and_exits_with_an_error() {
        let steps = vec![Step::Fail(ConnectError::Fatal("version mismatch".into()))];
        let mut client = start(script(steps), fast());
        client.send(&request(1, "initialize")).await;
        let reply = client.next().await;
        assert_eq!(reply["error"]["code"], INCOMPATIBLE_CODE);
        assert!(reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("version mismatch"));
        let result = tokio::time::timeout(Duration::from_secs(5), client.done)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result, Err(ProxyError::Fatal("version mismatch".into())));
    }

    #[tokio::test]
    async fn a_daemon_that_changes_protocol_across_a_restart_is_fatal() {
        let (first, mut one) = pair();
        let (second, mut two) = pair();
        let mut client = start(script(vec![Step::Link(first), Step::Link(second)]), fast());
        handshake(&mut client, &mut one).await;
        one.close();
        let rehandshake = two.next().await;
        two.reply(init_result(rehandshake["id"].clone(), "2099-01-01"));
        let result = tokio::time::timeout(Duration::from_secs(5), client.done)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(ProxyError::Fatal(m)) if m.contains("2099")));
    }

    #[tokio::test]
    async fn a_silent_daemon_is_pinged_and_replaced_when_it_does_not_answer() {
        let (first, mut one) = pair();
        let (second, mut two) = pair();
        let mut options = fast();
        options.ping_interval = Duration::from_millis(50);
        let mut client = start(script(vec![Step::Link(first), Step::Link(second)]), options);
        handshake(&mut client, &mut one).await;
        client.send(&request(11, "tools/call")).await;
        assert_eq!(one.next().await["id"], 11);
        let ping = one.next().await;
        assert_eq!(ping["method"], "ping");
        assert!(ping["id"].as_str().unwrap().starts_with(RESERVED_PREFIX));
        let lost = client.next().await;
        assert_eq!(lost["id"], 11);
        assert_eq!(lost["error"]["code"], LOST_CODE);
        assert_eq!(two.next().await["method"], "initialize");
    }

    #[tokio::test]
    async fn a_ping_reply_is_swallowed_and_keeps_the_link() {
        let (link, mut peer) = pair();
        let mut options = fast();
        options.ping_interval = Duration::from_millis(40);
        let mut client = start(script(vec![Step::Link(link)]), options);
        handshake(&mut client, &mut peer).await;
        for _ in 0..3 {
            let ping = peer.next().await;
            assert_eq!(ping["method"], "ping");
            peer.reply(json!({"jsonrpc":"2.0","id":ping["id"],"result":{}}));
        }
        assert!(client.output.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_wall_clock_jump_probes_at_once() {
        let (link, mut peer) = pair();
        let offset = Arc::new(Mutex::new(Duration::ZERO));
        let mut options = fast();
        let shared = Arc::clone(&offset);
        options.wall = Arc::new(move || SystemTime::now() + *shared.lock().unwrap());
        let mut client = start(script(vec![Step::Link(link)]), options);
        handshake(&mut client, &mut peer).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        *offset.lock().unwrap() = Duration::from_secs(600);
        assert_eq!(peer.next().await["method"], "ping");
    }

    #[tokio::test]
    async fn closing_stdin_drains_pending_replies_before_exiting() {
        let (link, mut peer) = pair();
        let mut client = start(script(vec![Step::Link(link)]), fast());
        handshake(&mut client, &mut peer).await;
        client.send(&request(12, "tools/call")).await;
        assert_eq!(peer.next().await["id"], 12);
        client.input = None;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(peer.from_proxy.recv().await.is_none());
        peer.reply(json!({"jsonrpc":"2.0","id":12,"result":{"late":true}}));
        peer.close();
        assert_eq!(client.next().await["result"]["late"], true);
        assert_eq!(client.done.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn closing_stdin_with_no_daemon_exits_cleanly() {
        let client = start(script(vec![]), fast());
        assert_eq!(client.finish().await, Ok(()));
    }

    #[tokio::test]
    async fn an_output_that_goes_away_ends_the_proxy_without_error() {
        let (link, mut peer) = pair();
        let (input, proxy_in) = tokio::io::duplex(1 << 16);
        let (proxy_out, reader) = tokio::io::duplex(16);
        drop(reader);
        let done = tokio::spawn(run_proxy(
            script(vec![Step::Link(link)]),
            fast(),
            proxy_in,
            proxy_out,
        ));
        let mut input = input;
        input
            .write_all(format!("{}\n", request(1, "initialize")).as_bytes())
            .await
            .unwrap();
        let seen = peer.next().await;
        peer.reply(init_result(seen["id"].clone(), "2025-11-25"));
        assert_eq!(done.await.unwrap(), Ok(()));
    }

    #[test]
    fn options_read_second_overrides() {
        let options =
            ProxyOptions::from_lookup(&|k| (k == "NANNA_PROXY_QUEUE_SECS").then(|| "2.5".into()));
        assert_eq!(options.queue_window, Duration::from_millis(2500));
        let options = ProxyOptions::from_lookup(&|_| Some("garbage".into()));
        assert_eq!(options.ping_timeout, Duration::from_secs(10));
    }
}
