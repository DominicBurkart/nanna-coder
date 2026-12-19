#![cfg(unix)]

#[path = "model_lifecycle_support/podman.rs"]
mod podman;
#[path = "model_lifecycle_support/podman_scratch.rs"]
mod podman_scratch;

use harness::model_lifecycle::{HealthProbe, ModelKey, OllamaProbe, Readiness};
use podman::*;
use podman_scratch::*;
use proptest::prelude::*;
use proptest::test_runner::Config as ProptestConfig;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Request {
    method: String,
    target: String,
    body: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Answer {
    Status(u16),
    Late(u16, Duration),
    Silence,
    Close,
    Stall(u16),
}

struct Server {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn start(tags: Answer, show: Answer) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, count, halt) = (requests.clone(), connections.clone(), stop.clone());
        thread::spawn(move || {
            while !halt.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        count.fetch_add(1, Ordering::SeqCst);
                        let (seen, halt) = (seen.clone(), halt.clone());
                        thread::spawn(move || serve(stream, tags, show, &seen, &halt));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            addr,
            requests,
            connections,
            stop,
        }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn parse_request(buffer: &[u8]) -> Option<Request> {
    let end = buffer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let body = buffer.get(end + 4..end + 4 + length)?.to_vec();
    Some(Request {
        method,
        target,
        body,
    })
}

fn serve(
    mut stream: TcpStream,
    tags: Answer,
    show: Answer,
    seen: &Mutex<Vec<Request>>,
    halt: &AtomicBool,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let start = Instant::now();
    let mut buffer = Vec::new();
    let request = loop {
        if halt.load(Ordering::SeqCst) || start.elapsed() > HANG_LIMIT {
            return;
        }
        if let Some(request) = parse_request(&buffer) {
            break request;
        }
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
    };
    let answer = if request.target.ends_with("/api/tags") {
        tags
    } else if request.target.ends_with("/api/show") {
        show
    } else {
        Answer::Status(418)
    };
    seen.lock().unwrap().push(request);
    let status = match answer {
        Answer::Status(status) => status,
        Answer::Late(status, delay) => {
            thread::sleep(delay);
            status
        }
        Answer::Silence => {
            while !halt.load(Ordering::SeqCst) && start.elapsed() < HANG_LIMIT {
                thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        Answer::Close => return,
        Answer::Stall(status) => {
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n"
            );
            let _ = stream.flush();
            while !halt.load(Ordering::SeqCst) && start.elapsed() < HANG_LIMIT {
                thread::sleep(Duration::from_millis(20));
            }
            return;
        }
    };
    let body = r#"{"models":[]}"#;
    let length = if status == 204 || status == 304 {
        0
    } else {
        body.len()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{}",
        &body[..length]
    );
    let _ = stream.flush();
}

const MODEL: &str = "sample-model:q4";

fn probe_once(endpoint: SocketAddr, request_timeout: Duration) -> Readiness {
    within(move || {
        let probe = OllamaProbe::new(request_timeout);
        let key = ModelKey::parse(MODEL).expect("valid model");
        probe.probe(endpoint, &key)
    })
}

fn is_not_ready(readiness: &Readiness) -> bool {
    matches!(readiness, Readiness::NotReady(_))
}

#[test]
fn c39_both_ok_is_ready() {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    assert_eq!(probe_once(server.addr, LONG), Readiness::Ready);
}

#[test]
fn c39_calls_tags_then_show_with_the_model_key() {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    probe_once(server.addr, LONG);
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(
        (requests[0].method.as_str(), requests[0].target.as_str()),
        ("GET", "/api/tags")
    );
    assert_eq!(
        (requests[1].method.as_str(), requests[1].target.as_str()),
        ("POST", "/api/show")
    );
    let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body, serde_json::json!({ "model": MODEL }));
}

#[test]
fn c39_sends_the_canonical_key() {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    let endpoint = server.addr;
    within(move || {
        let probe = OllamaProbe::new(LONG);
        let key = ModelKey::parse("registry.ollama.ai/library/Sample").expect("valid model");
        probe.probe(endpoint, &key)
    });
    let requests = server.requests();
    let body: serde_json::Value =
        serde_json::from_slice(&requests.last().expect("show was called").body).unwrap();
    assert_eq!(body, serde_json::json!({ "model": "sample:latest" }));
}

#[test]
fn c39_show_not_found_is_model_missing() {
    let server = Server::start(Answer::Status(200), Answer::Status(404));
    assert_eq!(probe_once(server.addr, LONG), Readiness::ModelMissing);
}

#[test]
fn c39_every_other_status_pair_is_not_ready() {
    for (tags, show) in [
        (404, 200),
        (404, 404),
        (500, 200),
        (503, 404),
        (201, 200),
        (204, 200),
        (200, 201),
        (200, 204),
        (200, 400),
        (200, 401),
        (200, 500),
        (200, 503),
        (302, 200),
        (200, 302),
    ] {
        let server = Server::start(Answer::Status(tags), Answer::Status(show));
        let readiness = probe_once(server.addr, LONG);
        assert!(is_not_ready(&readiness), "{tags}/{show}: {readiness:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn c39_readiness_follows_the_two_statuses(
        tags in prop_oneof![Just(200u16), 200u16..600],
        show in prop_oneof![Just(200u16), Just(404u16), 200u16..600],
    ) {
        let server = Server::start(Answer::Status(tags), Answer::Status(show));
        let readiness = probe_once(server.addr, LONG);
        match (tags, show) {
            (200, 200) => prop_assert_eq!(readiness, Readiness::Ready),
            (200, 404) => prop_assert_eq!(readiness, Readiness::ModelMissing),
            _ => prop_assert!(is_not_ready(&readiness), "{tags}/{show}: {readiness:?}"),
        }
    }
}

#[test]
fn c39_refused_connection_is_not_ready() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let endpoint = listener.local_addr().unwrap();
    drop(listener);
    let readiness = probe_once(endpoint, LONG);
    assert!(is_not_ready(&readiness), "{readiness:?}");
}

fn silent_request_is_bounded(tags: Answer, show: Answer) {
    let server = Server::start(tags, show);
    let endpoint = server.addr;
    let start = Instant::now();
    let readiness = probe_once(endpoint, Duration::from_secs(1));
    assert!(is_not_ready(&readiness), "{readiness:?}");
    assert!(start.elapsed() < PATIENCE, "unbounded request");
}

#[test]
fn c39_silent_tags_request_is_bounded() {
    silent_request_is_bounded(Answer::Silence, Answer::Status(200));
}

#[test]
fn c39_silent_show_request_is_bounded() {
    silent_request_is_bounded(Answer::Status(200), Answer::Silence);
}

#[test]
fn c39_the_bound_applies_to_each_request_separately() {
    let delay = Duration::from_secs(4);
    let server = Server::start(Answer::Late(200, delay), Answer::Late(200, delay));
    assert_eq!(
        probe_once(server.addr, Duration::from_secs(7)),
        Readiness::Ready
    );
}

#[test]
fn c39_the_configured_timeout_is_the_bound() {
    let late = Answer::Late(200, Duration::from_secs(8));
    for (tags, show) in [(late, Answer::Status(200)), (Answer::Status(200), late)] {
        let server = Server::start(tags, show);
        let readiness = probe_once(server.addr, Duration::from_secs(1));
        assert!(is_not_ready(&readiness), "{readiness:?}");
    }
}

#[test]
fn c39_a_dropped_connection_is_not_ready() {
    for (tags, show) in [
        (Answer::Close, Answer::Status(200)),
        (Answer::Status(200), Answer::Close),
    ] {
        let server = Server::start(tags, show);
        let readiness = probe_once(server.addr, LONG);
        assert!(is_not_ready(&readiness), "{readiness:?}");
    }
}

#[test]
fn c39_a_stalled_response_body_is_bounded() {
    for (tags, show) in [
        (Answer::Stall(200), Answer::Status(200)),
        (Answer::Status(200), Answer::Stall(200)),
    ] {
        let server = Server::start(tags, show);
        let start = Instant::now();
        let readiness = probe_once(server.addr, Duration::from_secs(1));
        assert_ne!(readiness, Readiness::ModelMissing);
        assert!(start.elapsed() < PATIENCE, "unbounded body read");
    }
}

#[test]
fn c39_one_probe_asks_the_server_every_time() {
    let healthy = Server::start(Answer::Status(200), Answer::Status(200));
    let missing = Server::start(Answer::Status(200), Answer::Status(404));
    let (first, second) = (healthy.addr, missing.addr);
    let answers = within(move || {
        let probe = OllamaProbe::new(LONG);
        let key = ModelKey::parse(MODEL).expect("valid model");
        [first, second, first].map(|endpoint| probe.probe(endpoint, &key))
    });
    assert_eq!(
        answers,
        [Readiness::Ready, Readiness::ModelMissing, Readiness::Ready]
    );
    assert_eq!(healthy.requests().len(), 4);
    assert_eq!(missing.requests().len(), 2);
}

fn probe_on_runtime(mut builder: tokio::runtime::Builder) {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    let endpoint = server.addr;
    let readiness = within(move || {
        let runtime = builder.enable_all().build().unwrap();
        runtime.block_on(async move {
            discard(OllamaProbe::new(LONG));
            let probe = OllamaProbe::new(LONG);
            let key = ModelKey::parse(MODEL).expect("valid model");
            let readiness = probe.probe(endpoint, &key);
            let copy = probe.clone();
            discard(probe);
            discard(copy);
            readiness
        })
    });
    assert_eq!(readiness, Readiness::Ready);
}

#[test]
fn c39_usable_on_a_current_thread_runtime() {
    probe_on_runtime(tokio::runtime::Builder::new_current_thread());
}

#[test]
fn c39_usable_on_a_multi_thread_runtime() {
    probe_on_runtime(tokio::runtime::Builder::new_multi_thread());
}

const PROXY_TARGET: &str = "NANNA_C39_TARGET";

#[test]
fn c39_probe_ignores_proxy_variables() {
    if let Ok(target) = std::env::var(PROXY_TARGET) {
        let endpoint: SocketAddr = target.parse().unwrap();
        assert_eq!(probe_once(endpoint, LONG), Readiness::Ready);
        return;
    }
    let target = Server::start(Answer::Status(200), Answer::Status(200));
    let proxy = Server::start(Answer::Status(502), Answer::Status(502));
    let proxy_url = format!("http://{}", proxy.addr);
    let scratch = Scratch::new();
    let log = scratch.path("child.log");
    let sink = fs::File::create(&log).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "c39_probe_ignores_proxy_variables",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROXY_TARGET, target.addr.to_string())
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("REQUEST_METHOD")
        .stdin(Stdio::null())
        .stdout(sink.try_clone().unwrap())
        .stderr(sink);
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        command.env(name, &proxy_url);
    }
    let mut child = Reaped(command.spawn().unwrap());
    let status = child.finish(HANG_LIMIT + PATIENCE);
    let output = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        status.is_some_and(|status| status.success()),
        "probe under proxy variables failed:\n{output}"
    );
    assert!(output.contains("1 passed"), "{output}");
    assert_eq!(proxy.connections.load(Ordering::SeqCst), 0, "proxy used");
    assert_eq!(target.requests().len(), 2);
}
