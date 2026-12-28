use std::path::Path;

use super::lineage::{RootId, SessionId};
use super::message::{DeliveryState, MessageId, StoredMessage};
use super::operator::{
    quarantine_list_report, resolve_report_with, sessions_report, show_report_with, test_grant,
    OperatorError, ResolveAction,
};
use super::readonly::seed::{message, record};
use super::runtime::tests::{open_runtime, opening, restore_from};
use super::runtime::{HubPaths, HubRuntime};
use super::session::{SessionRecord, SessionStatus};
use super::store::{
    HubLock, JsonlMessageStore, JsonlSessionStore, MessageStore, SessionStore, StoreError,
};
use crate::scheduler::{ClaimedQueueStore, QueueStore, QueuedTask};
use crate::task::TaskId;

fn first_server(dir: &Path) -> HubPaths {
    HubPaths::beside(&dir.join("queue.jsonl"), None, None)
}

fn open(paths: &HubPaths) -> HubRuntime {
    let runtime = open_runtime(paths, opening());
    assert!(runtime.is_available());
    runtime
}

fn wait_until_free(dir: &Path) {
    let started = std::time::Instant::now();
    while HubLock::acquire(dir).is_err() {
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn session_id(task: &str) -> SessionId {
    SessionId::from_task(TaskId(task.to_string()))
}

fn mcp(n: u128) -> RootId {
    RootId::mcp(uuid::Uuid::from_u128(n))
}

fn id_of(n: u128) -> String {
    uuid::Uuid::from_u128(n).to_string()
}

fn held(n: u128) -> StoredMessage {
    message(n, DeliveryState::Quarantined, &format!("text-{n}"))
}

fn put(runtime: &HubRuntime, stored: StoredMessage) {
    runtime.hub().unwrap().messages.append(stored).unwrap();
}

fn enrol(runtime: &HubRuntime, session: SessionRecord) {
    runtime.hub().unwrap().sessions.upsert(session).unwrap();
}

fn knows(runtime: &HubRuntime, task: &str) -> bool {
    let sessions = &runtime.hub().unwrap().sessions;
    sessions.get(session_id(task)).unwrap().is_some()
}

fn holds(runtime: &HubRuntime, n: u128) -> Option<DeliveryState> {
    let messages = &runtime.hub().unwrap().messages;
    let id = MessageId::from_uuid(uuid::Uuid::from_u128(n));
    messages.get(id).unwrap().map(|found| found.state)
}

fn resolve(paths: &HubPaths, n: u128, action: ResolveAction) -> Result<String, OperatorError> {
    resolve_report_with(&test_grant(), paths, &id_of(n), action, false)
}

fn seed(paths: &HubPaths, messages: Vec<StoredMessage>, sessions: Vec<SessionRecord>) {
    let hub = paths.sessions.parent().unwrap();
    let lock = HubLock::acquire(hub).unwrap();
    let store = JsonlMessageStore::open(&paths.messages, &lock).unwrap();
    for stored in messages {
        store.append(stored).unwrap();
    }
    let table = JsonlSessionStore::open(&paths.sessions, &lock).unwrap();
    for session in sessions {
        table.upsert(session).unwrap();
    }
    drop((store, table, lock));
    wait_until_free(hub);
}

#[test]
fn two_servers_of_one_state_directory_both_have_a_hub_and_neither_lock_is_shared() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    let (first, second) = (open(&base), open(&base.for_server(1)));
    for held_dir in [dir.path().to_path_buf(), dir.path().join("hub.server-1")] {
        assert!(matches!(
            HubLock::acquire(&held_dir),
            Err(StoreError::Locked)
        ));
    }
    assert!(!open_runtime(&base, opening()).is_available());
    assert!(!open_runtime(&base.for_server(1), opening()).is_available());
    drop((first, second));
}

#[test]
fn neither_server_sees_the_sessions_or_messages_of_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    let (first, second) = (open(&base), open(&base.for_server(1)));
    enrol(&first, record("mine", "coder", mcp(1)));
    enrol(&second, record("theirs", "coder", mcp(1)));
    put(&first, held(1));
    put(&second, held(2));
    assert!(knows(&first, "mine") && !knows(&first, "theirs"));
    assert!(knows(&second, "theirs") && !knows(&second, "mine"));
    assert_eq!(holds(&first, 2), None);
    assert_eq!(holds(&second, 1), None);
}

#[test]
fn a_second_servers_quarantine_is_listed_and_shown_while_both_run() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    let (first, second) = (open(&base), open(&base.for_server(1)));
    let mut older = held(2);
    older.sent_at = jiff::Timestamp::from_second(1_600_000_000).unwrap();
    put(&first, held(1));
    put(&second, older);
    let listed = quarantine_list_report(&base, false).unwrap();
    let ids: Vec<&str> = listed
        .lines()
        .filter_map(|line| line.split(' ').next())
        .collect();
    assert_eq!(ids, vec![id_of(2), id_of(1)]);
    let shown = show_report_with(&test_grant(), &base, &id_of(2), false).unwrap();
    assert!(shown.contains("body text-2"), "{shown}");
}

#[test]
fn release_in_a_later_server_is_refused_whether_it_runs_or_not() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    let (first, second) = (open(&base), open(&base.for_server(1)));
    put(&second, held(2));
    let alive = resolve(&base, 2, ResolveAction::Release).unwrap_err();
    assert!(matches!(alive, OperatorError::ReleaseOtherServer));
    assert_eq!(holds(&second, 2), Some(DeliveryState::Quarantined));
    drop(second);
    wait_until_free(&dir.path().join("hub.server-1"));
    let exited = resolve(&base, 2, ResolveAction::Release).unwrap_err();
    assert_eq!(exited.to_string(), alive.to_string());
    wait_until_free(&dir.path().join("hub.server-1"));
    assert_eq!(
        holds(&open(&base.for_server(1)), 2),
        Some(DeliveryState::Quarantined)
    );
    drop(first);
}

#[test]
fn drop_waits_for_the_server_that_holds_the_message_and_not_for_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    let (first, second) = (open(&base), open(&base.for_server(1)));
    put(&second, held(2));
    let busy = resolve(&base, 2, ResolveAction::Drop).unwrap_err();
    assert!(matches!(busy, OperatorError::HubInUse));
    drop(second);
    wait_until_free(&dir.path().join("hub.server-1"));
    let done = resolve(&base, 2, ResolveAction::Drop).unwrap();
    assert_eq!(done, format!("dropped {}: expired", id_of(2)));
    wait_until_free(&dir.path().join("hub.server-1"));
    assert_eq!(
        holds(&open(&base.for_server(1)), 2),
        Some(DeliveryState::Expired)
    );
    drop(first);
}

#[test]
fn every_id_that_is_not_quarantined_anywhere_gets_one_answer() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    let (first, second) = (open(&base), open(&base.for_server(1)));
    put(&second, message(3, DeliveryState::Expired, "done"));
    let mut answers = Vec::new();
    for action in [ResolveAction::Release, ResolveAction::Drop] {
        for id in [id_of(3), id_of(9), "not-an-id".to_string()] {
            let refused = resolve_report_with(&test_grant(), &base, &id, action, false);
            answers.push(refused.unwrap_err().to_string());
        }
    }
    answers.dedup();
    assert_eq!(answers, vec![OperatorError::NotQuarantined.to_string()]);
    drop((first, second));
}

fn seen_at(task: &str, identity: &str, created: i64, active: i64) -> SessionRecord {
    let mut session = record(task, identity, mcp(1));
    session.created_at = jiff::Timestamp::from_second(created).unwrap();
    session.last_activity = jiff::Timestamp::from_second(active).unwrap();
    session
}

fn identities(listing: &str) -> Vec<String> {
    let field = |line: &str| {
        let after = line.split("identity=").nth(1).unwrap_or_default();
        let value = after.split(" status=").next().unwrap_or_default();
        value
            .split(' ')
            .find(|part| part.starts_with("id-"))
            .unwrap_or_default()
            .to_string()
    };
    listing.lines().map(field).collect()
}

#[test]
fn a_root_is_listed_across_servers_with_the_newest_copy_of_each_session() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    seed(
        &base,
        vec![],
        vec![
            seen_at("moved", "id-new", 20, 90),
            seen_at("kept", "id-kept", 30, 80),
        ],
    );
    seed(
        &base.for_server(1),
        vec![],
        vec![
            seen_at("moved", "id-old", 10, 50),
            seen_at("kept", "id-stale", 30, 80),
            seen_at("only-there", "id-there", 40, 40),
        ],
    );
    let whole = format!("mcp-{}", uuid::Uuid::from_u128(1));
    for root in ["only-there", whole.as_str()] {
        let listed = sessions_report(&base, root, false).unwrap();
        assert_eq!(
            identities(&listed),
            vec!["id-new", "id-kept", "id-there"],
            "{listed}"
        );
    }
    let unknown = sessions_report(&base, "nobody", false).unwrap_err();
    assert!(matches!(unknown, OperatorError::UnknownRoot));
}

#[test]
fn activity_breaks_a_tie_between_copies_created_together() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    seed(&base, vec![], vec![seen_at("t", "id-first", 10, 10)]);
    seed(
        &base.for_server(2),
        vec![],
        vec![seen_at("t", "id-second", 10, 20)],
    );
    let listed = sessions_report(&base, "t", false).unwrap();
    assert_eq!(identities(&listed), vec!["id-second"], "{listed}");
}

#[test]
fn servers_that_never_ran_are_skipped_and_reading_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    assert_eq!(base.every_server(), vec![base.clone()]);
    std::fs::create_dir(dir.path().join("hub.server-3")).unwrap();
    assert_eq!(base.every_server(), vec![base.clone(), base.for_server(3)]);
    assert_eq!(
        quarantine_list_report(&base, false).unwrap(),
        "no quarantined messages"
    );
    assert_eq!(
        sessions_report(&base, "plan-a", false).unwrap(),
        "no sessions in this root"
    );
    let inside = std::fs::read_dir(dir.path().join("hub.server-3")).unwrap();
    assert_eq!(inside.count(), 0);
}

#[test]
fn a_server_hub_that_cannot_be_read_fails_the_listing_instead_of_shortening_it() {
    let dir = tempfile::tempdir().unwrap();
    let base = first_server(dir.path());
    seed(&base, vec![held(1)], vec![]);
    let broken = dir.path().join("hub.server-1");
    std::fs::create_dir(&broken).unwrap();
    std::fs::write(broken.join("messages.jsonl"), "{not json}\n").unwrap();
    std::fs::write(broken.join("sessions.jsonl"), "{not json}\n").unwrap();
    assert!(quarantine_list_report(&base, false).is_err());
    assert!(show_report_with(&test_grant(), &base, &id_of(9), false).is_err());
    assert!(sessions_report(&base, "plan-a", false).is_err());
    assert!(resolve(&base, 9, ResolveAction::Drop).is_err());
    assert!(resolve(&base, 1, ResolveAction::Drop).is_ok());
    std::fs::remove_dir_all(&broken).unwrap();
    std::fs::write(&broken, "a file where a hub belongs").unwrap();
    assert!(quarantine_list_report(&base, false).is_err());
}

#[test]
fn overrides_keep_each_server_apart_and_leave_the_first_one_where_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    let sessions = a.join("s.jsonl");
    let messages = b.join("m.jsonl");
    let base = HubPaths::beside(
        &dir.path().join("queue.jsonl"),
        sessions.to_str(),
        messages.to_str(),
    );
    assert_eq!(base.for_server(0), base);
    let later = base.for_server(2);
    assert_eq!(later.sessions, a.join("hub.server-2").join("s.jsonl"));
    assert_eq!(later.messages, b.join("hub.server-2").join("m.jsonl"));
    assert_eq!(later.server, 2);
    let named = dir.path().join("c").join("act.jsonl");
    assert_eq!(base.activity(named.to_str()), named);
    assert_eq!(
        later.activity(named.to_str()),
        dir.path().join("c").join("hub.server-2").join("act.jsonl")
    );
    assert_eq!(
        later.activity(None),
        a.join("hub.server-2").join("activity.jsonl")
    );
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::create_dir(a.join("hub.server-2")).unwrap();
    assert_eq!(base.every_server(), vec![base.clone(), later]);
    assert_eq!(
        quarantine_list_report(&base, false).unwrap(),
        "no quarantined messages"
    );
    assert_eq!(
        sessions_report(&base, "plan-a", false).unwrap(),
        "no sessions in this root"
    );
    std::fs::remove_dir(a.join("hub.server-2")).unwrap();
    std::fs::create_dir(b.join("hub.server-2")).unwrap();
    assert_eq!(
        sessions_report(&base, "plan-a", false).unwrap(),
        "no sessions in this root"
    );
}

fn claim_first(base: &Path, entries: usize) -> ClaimedQueueStore {
    let started = std::time::Instant::now();
    let mut claimed = ClaimedQueueStore::claim(base).unwrap();
    while claimed.server() != 0 || claimed.load().unwrap().len() != entries {
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        drop(claimed);
        std::thread::sleep(std::time::Duration::from_millis(10));
        claimed = ClaimedQueueStore::claim(base).unwrap();
    }
    claimed
}

#[tokio::test]
async fn a_task_taken_over_from_a_dead_server_gets_none_of_its_old_messages() {
    let dir = tempfile::tempdir().unwrap();
    let queue = dir.path().join("queue.jsonl");
    let base = first_server(dir.path());
    let task = QueuedTask::new("tidy the docs", dir.path().to_path_buf(), "HEAD", "m", 1)
        .with_identity_hint(Some("rust-implementer".to_string()));
    let name = task.id.0.clone();
    {
        let first = ClaimedQueueStore::claim(&queue).unwrap();
        let second = ClaimedQueueStore::claim(&queue).unwrap();
        second.insert(&task).unwrap();
        let hub = open(&base.for_server(second.server()));
        enrol(&hub, record(&name, "rust-implementer", mcp(1)));
        let mut waiting = message(5, DeliveryState::Pending, "old");
        waiting.to = session_id(&name);
        put(&hub, waiting);
        drop(first);
    }
    wait_until_free(&dir.path().join("hub.server-1"));
    let adopter = claim_first(&queue, 1);
    let runtime = open(&base.for_server(adopter.server()));
    let manager = restore_from(&runtime, Box::new(adopter)).await;
    let hub = runtime.hub().unwrap();
    let registered = hub.sessions.get(session_id(&name)).unwrap().unwrap();
    assert_eq!(registered.status, SessionStatus::Pending);
    assert!(hub
        .messages
        .inbox(session_id(&name), None, 10)
        .unwrap()
        .is_empty());
    assert_eq!(
        holds(&open(&base.for_server(1)), 5),
        Some(DeliveryState::Pending)
    );
    drop(manager);
}

#[tokio::test]
async fn an_orphan_sweep_of_the_old_server_does_not_outrank_the_copy_that_took_over() {
    let dir = tempfile::tempdir().unwrap();
    let queue = dir.path().join("queue.jsonl");
    let base = first_server(dir.path());
    let mut live = seen_at("t", "id-live", 100, 200);
    live.status = SessionStatus::Completed;
    seed(&base, vec![], vec![live]);
    seed(
        &base.for_server(1),
        vec![],
        vec![seen_at("t", "id-stale", 10, 20)],
    );
    let first = ClaimedQueueStore::claim(&queue).unwrap();
    let second = ClaimedQueueStore::claim(&queue).unwrap();
    let hub = open(&base.for_server(second.server()));
    let manager = restore_from(&hub, Box::new(second)).await;
    let swept = hub.hub().unwrap().sessions.get(session_id("t")).unwrap();
    let swept = swept.unwrap();
    assert_eq!(swept.status, SessionStatus::Failed);
    assert!(swept.last_activity > jiff::Timestamp::from_second(200).unwrap());
    let listed = sessions_report(&base, "t", false).unwrap();
    assert_eq!(identities(&listed), vec!["id-live"], "{listed}");
    assert!(listed.contains("status=completed"), "{listed}");
    drop((first, manager));
}
