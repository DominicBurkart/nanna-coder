use super::activity_sink::tests::{capture, text};
use super::runtime::tests::{bound, open_runtime, opening, paths};
use super::runtime::{librarian_model, HubOpen, HubRuntime, LibrarianConfig};
use crate::auditor::ReasonCode;
use crate::auditor::ScriptedSpawnAuditor as MockProvider;
use crate::hub::error::HubError;
use crate::hub::librarian::Librarian;
use crate::hub::librarian::{LibrarianFailure, LibrarianReply, LibrarianRun};
use crate::hub::lineage::Lineage;
use crate::hub::lineage::RootId;
use crate::hub::lineage::SessionBinding;
use crate::hub::query::RawLibrarianAnswer;
use crate::hub::query_flow::QueryRequest;
use crate::hub::store::InMemoryActivityStore;
use crate::identity::{IdentityCatalog, LIBRARIAN_IDENTITY};
use crate::task::{TaskId, UnavailableLibrarian};
use crate::test_support::escalation::{plane, CapturingSink};
use jiff::Timestamp;
use model::ModelProvider;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use uuid::Uuid;

const ALLOW: &str = r#"{"verdict":"allow","rationale":"fits the card"}"#;
const SECRET: &str = "ghp_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
const CANARY: &str = "canaryzebra";

#[derive(Debug, Clone)]
struct Seen {
    identity: String,
    model: String,
    subtask: String,
}

struct Script {
    runs: AtomicUsize,
    seen: Mutex<Vec<Seen>>,
}

impl Script {
    fn new() -> Arc<Self> {
        let seen = Mutex::new(Vec::new());
        Arc::new(Self {
            runs: AtomicUsize::new(0),
            seen,
        })
    }
}

#[async_trait::async_trait]
impl Librarian for Script {
    fn ready(&self) -> bool {
        true
    }

    async fn answer(&self, run: LibrarianRun) -> Result<LibrarianReply, LibrarianFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let (allowed, _view) = run.unpack();
        self.seen.lock().unwrap().push(Seen {
            identity: allowed.identity().name().to_string(),
            model: allowed.model().to_string(),
            subtask: allowed.request().subtask.clone(),
        });
        let raw = RawLibrarianAnswer::new("{\"matches\":[]}".to_string()).unwrap();
        Ok(LibrarianReply {
            raw,
            task: TaskId("lib-task".to_string()),
        })
    }
}

fn auditor_card() -> crate::identity::AgentIdentity {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/identities/global"
    );
    IdentityCatalog::load(dir)
        .unwrap()
        .get("auditor")
        .unwrap()
        .clone()
}

fn config(dir: &Path, seam: Arc<dyn Librarian>) -> LibrarianConfig {
    let log = dir.join("librarian_audit.jsonl");
    LibrarianConfig::new("configured-model", auditor_card(), log, seam)
}

fn open_retrying(dir: &Path, make: &dyn Fn() -> HubOpen) -> HubRuntime {
    let mut runtime = open_runtime(&paths(dir), make());
    for _ in 0..40 {
        if runtime.is_available() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        runtime = open_runtime(&paths(dir), make());
    }
    runtime
}

struct Rig {
    runtime: HubRuntime,
    provider: Arc<MockProvider>,
    sink: Arc<CapturingSink>,
    seam: Arc<Script>,
    dir: tempfile::TempDir,
}

fn rig_with(replies: &[&str], seam: Option<Arc<dyn Librarian>>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::replying(replies);
    let sink = CapturingSink::new(false);
    let script = Script::new();
    let seam = seam.unwrap_or_else(|| script.clone());
    let make = || {
        let model: Arc<dyn ModelProvider> = provider.clone();
        let open = HubOpen::new(model, "auditor-model", plane(&sink));
        open.with_session_librarian(config(dir.path(), seam.clone()))
    };
    let runtime = open_retrying(dir.path(), &make);
    assert!(runtime.is_available());
    Rig {
        runtime,
        provider,
        sink,
        seam: script,
        dir,
    }
}

fn rig(seam: Option<Arc<dyn Librarian>>) -> Rig {
    rig_with(&[ALLOW], seam)
}

fn agent(rig: &Rig, root: &RootId, name: &str) -> SessionBinding {
    let card = crate::identity::example();
    let lineage = Lineage::root_child(root.clone());
    let binding = bound(&card, TaskId(name.to_string()), lineage);
    let registry = rig.runtime.registry().unwrap();
    registry
        .register(&binding, "work on the parser", Timestamp::now())
        .unwrap();
    binding
}

fn with_librarian_record(rig: &Rig, caller: &SessionBinding) {
    let card = crate::identity::librarian_identity().unwrap();
    let lineage = Lineage::child_of(caller.session().clone(), caller.lineage()).unwrap();
    let binding = bound(&card, TaskId("lib-task".to_string()), lineage);
    let registry = rig.runtime.registry().unwrap();
    registry
        .register_librarian_session(&binding, 1, Timestamp::now())
        .unwrap();
}

fn two_agents(rig: &Rig) -> SessionBinding {
    let root = RootId::mcp(Uuid::from_u128(7));
    let me = agent(rig, &root, "me");
    agent(rig, &root, "peer");
    with_librarian_record(rig, &me);
    me
}

async fn ask(rig: &Rig, me: &SessionBinding, text: &str) -> Result<usize, HubError> {
    let hub = rig.runtime.hub().unwrap();
    let answer = hub.query(me, &QueryRequest::new(text, 5)).await?;
    Ok(answer.matches.len())
}

fn audit_file(rig: &Rig) -> PathBuf {
    rig.dir.path().join("librarian_audit.jsonl")
}

#[test]
fn the_librarian_config_debug_names_the_model_and_nothing_else() {
    let seam: Arc<dyn Librarian> = Arc::new(UnavailableLibrarian);
    let shown = format!("{:?}", config(Path::new("/x"), seam));
    assert_eq!(shown, "LibrarianConfig { model: \"configured-model\", .. }");
}

#[test]
fn a_hub_open_has_no_librarian_until_one_is_given() {
    assert!(opening().librarian.is_none());
    let seam: Arc<dyn Librarian> = Arc::new(UnavailableLibrarian);
    let given = opening().with_session_librarian(config(Path::new("/x"), seam));
    assert!(given.librarian.is_some());
}

#[test]
fn the_librarian_model_is_the_first_usable_of_configured_default_and_auditor() {
    assert_eq!(librarian_model(Some("flag"), Some("def"), "aud"), "flag");
    assert_eq!(librarian_model(None, Some("def"), "aud"), "def");
    assert_eq!(librarian_model(None, None, "aud"), "aud");
    assert_eq!(librarian_model(Some(""), Some("  "), "aud"), "aud");
    assert_eq!(librarian_model(Some(" "), Some("def"), "aud"), "def");
}

#[tokio::test]
async fn an_opened_hub_runs_a_query_on_the_configured_model_never_the_cards_placeholder() {
    let rig = rig(None);
    let me = two_agents(&rig);
    assert_eq!(
        ask(&rig, &me, "which session edits the parser")
            .await
            .unwrap(),
        0
    );
    let seen = rig.seam.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].identity, LIBRARIAN_IDENTITY);
    assert_eq!(seen[0].model, "configured-model");
    assert_ne!(seen[0].model, "builtin-default");
    let requests = rig.provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "auditor-model");
}

#[cfg(unix)]
#[tokio::test]
async fn the_librarian_audit_log_is_owner_only_and_holds_no_planted_secret() {
    use std::os::unix::fs::PermissionsExt;
    let rig = rig(None);
    let me = two_agents(&rig);
    let query = format!("who touched {SECRET} last");
    ask(&rig, &me, &query).await.unwrap();
    let path = audit_file(&rig);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let bytes = std::fs::read_to_string(&path).unwrap();
    assert_eq!(bytes.lines().count(), 1);
    assert!(bytes.contains(LIBRARIAN_IDENTITY));
    assert!(!bytes.contains(SECRET), "{bytes}");
    let seen = rig.seam.seen.lock().unwrap().clone();
    assert!(!seen[0].subtask.contains(SECRET));
}

#[tokio::test]
async fn a_spawn_escalation_on_a_query_reaches_the_plane_without_the_query() {
    let rig = rig(None);
    let me = two_agents(&rig);
    let query = format!("how do I deploy to production {CANARY}");
    let refused = ask(&rig, &me, &query).await.unwrap_err();
    assert!(matches!(refused, HubError::QueryRefused(codes) if codes == [ReasonCode::ScopeCreep]));
    assert_eq!(rig.seam.runs.load(Ordering::SeqCst), 0);
    let escalations = rig.sink.escalations();
    assert_eq!(escalations.len(), 1);
    let shown = format!("{escalations:?}");
    assert!(shown.contains(LIBRARIAN_IDENTITY), "{shown}");
    assert!(!shown.contains(CANARY), "{shown}");
    let audit = std::fs::read_to_string(audit_file(&rig)).unwrap();
    assert_eq!(audit.lines().count(), 1);
}

#[test]
fn the_script_librarian_is_ready() {
    assert!(Script::new().ready());
}

#[tokio::test]
async fn with_no_pi_route_a_query_fails_closed_and_costs_nothing() {
    let seam: Arc<dyn Librarian> = Arc::new(UnavailableLibrarian);
    let rig = rig(Some(seam));
    let me = two_agents(&rig);
    let failed = ask(&rig, &me, "which session edits the parser")
        .await
        .unwrap_err();
    assert!(matches!(failed, HubError::LibrarianFailed));
    assert!(rig.provider.requests.lock().unwrap().is_empty());
    assert!(rig.sink.escalations().is_empty());
    assert!(!audit_file(&rig).exists());
    let deploy = ask(&rig, &me, "how do I deploy to production")
        .await
        .unwrap_err();
    assert!(matches!(deploy, HubError::LibrarianFailed));
    assert!(rig.sink.escalations().is_empty());
}

#[tokio::test]
async fn a_hub_opened_with_no_librarian_fails_a_query_closed() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = open_retrying(dir.path(), &opening);
    let hub = runtime.hub().unwrap();
    let rig = Rig {
        runtime,
        provider: MockProvider::replying(&[]),
        sink: CapturingSink::new(false),
        seam: Script::new(),
        dir,
    };
    let me = two_agents(&rig);
    let request = QueryRequest::new("which session edits the parser", 5);
    let failed = hub.query(&me, &request).await.unwrap_err();
    assert!(matches!(failed, HubError::LibrarianFailed));
    assert!(!rig.dir.path().join("librarian_audit.jsonl").exists());
}

#[tokio::test]
async fn a_gate_that_cannot_be_built_leaves_the_hub_up_and_queries_failing_closed() {
    let (buf, _guard) = capture();
    let dir = tempfile::tempdir().unwrap();
    let script = Script::new();
    let blocked = dir.path().join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    let make = || {
        let log = blocked.clone();
        let seam: Arc<dyn Librarian> = script.clone();
        let broken = LibrarianConfig::new("m", crate::identity::example(), log, seam);
        opening().with_session_librarian(broken)
    };
    let runtime = open_retrying(dir.path(), &make);
    assert!(runtime.is_available());
    let rig = Rig {
        runtime,
        provider: MockProvider::replying(&[]),
        sink: CapturingSink::new(false),
        seam: script,
        dir,
    };
    let me = two_agents(&rig);
    let failed = ask(&rig, &me, "which session edits the parser")
        .await
        .unwrap_err();
    assert!(matches!(failed, HubError::LibrarianFailed));
    assert_eq!(rig.seam.runs.load(Ordering::SeqCst), 0);
    let logs = text(&buf);
    assert!(logs.contains("session librarian unavailable"), "{logs}");
}

#[tokio::test]
async fn an_audit_log_that_cannot_be_written_fails_the_query_closed_before_the_librarian_runs() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    let provider = MockProvider::replying(&[ALLOW]);
    let sink = CapturingSink::new(false);
    let script = Script::new();
    let make = || {
        let model: Arc<dyn ModelProvider> = provider.clone();
        let seam: Arc<dyn Librarian> = script.clone();
        let config = LibrarianConfig::new("m", auditor_card(), blocked.clone(), seam);
        HubOpen::new(model, "auditor-model", plane(&sink)).with_session_librarian(config)
    };
    let runtime = open_retrying(dir.path(), &make);
    let rig = Rig {
        runtime,
        provider,
        sink,
        seam: script,
        dir,
    };
    let me = two_agents(&rig);
    let failed = ask(&rig, &me, "which session edits the parser")
        .await
        .unwrap_err();
    assert!(matches!(failed, HubError::LibrarianFailed));
    assert_eq!(rig.seam.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn an_unavailable_hub_builds_no_gate_and_creates_no_audit_file() {
    let dir = tempfile::tempdir().unwrap();
    let held = open_retrying(dir.path(), &opening);
    assert!(held.is_available());
    let seam: Arc<dyn Librarian> = Arc::new(UnavailableLibrarian);
    let again = open_runtime(
        &paths(dir.path()),
        opening().with_session_librarian(config(dir.path(), seam)),
    );
    assert!(!again.is_available());
    assert!(!dir.path().join("librarian_audit.jsonl").exists());
}

#[test]
fn the_opened_hub_holds_the_activity_store_for_the_librarians_index() {
    let rig = rig(None);
    assert!(rig.runtime.activity().is_some());
    let hub = rig.runtime.hub().unwrap();
    assert!(!hub.install_activity(Arc::new(InMemoryActivityStore::new())));
}

#[tokio::test]
async fn a_second_librarian_installation_does_not_replace_the_first() {
    let rig = rig(None);
    let hub = rig.runtime.hub().unwrap();
    let card = auditor_card();
    let auditor: Box<dyn crate::auditor::Auditor> = Box::new(crate::auditor::RuleAuditor::new());
    let log = crate::auditor::AuditLog::in_memory();
    let gate = crate::hub::librarian::librarian_gate(auditor, log, card, "other").unwrap();
    let other: Arc<dyn Librarian> = Arc::new(UnavailableLibrarian);
    assert!(!hub.install_librarian(gate, other));
    let me = two_agents(&rig);
    assert_eq!(
        ask(&rig, &me, "which session edits the parser")
            .await
            .unwrap(),
        0
    );
    assert_eq!(rig.seam.runs.load(Ordering::SeqCst), 1);
}
