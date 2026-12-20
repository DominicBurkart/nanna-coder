use async_trait::async_trait;
use nanna::model_gate::{
    max_containers_from, GateError, ModelBackend, ModelGate, ModelPermit, RequestKey,
    START_TIMEOUT, STOP_TIMEOUT,
};
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

#[derive(Default)]
struct Fake {
    log: Mutex<Vec<String>>,
    live: Mutex<BTreeSet<String>>,
    peak: Mutex<usize>,
    fail_start: Mutex<BTreeSet<String>>,
    fail_stop: Mutex<BTreeSet<String>>,
    hang_start: Mutex<BTreeSet<String>>,
    hang_stop: Mutex<BTreeSet<String>>,
    slow_start: Mutex<BTreeSet<String>>,
    ready: tokio::sync::Notify,
}

impl Fake {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelBackend for Fake {
    async fn start(&self, model: &str) -> Result<String, String> {
        let hangs = self.hang_start.lock().unwrap().contains(model);
        if hangs {
            self.live.lock().unwrap().insert(model.to_string());
            std::future::pending::<()>().await;
        }
        if self.fail_start.lock().unwrap().contains(model) {
            return Err(format!("cannot start {model}"));
        }
        {
            let mut live = self.live.lock().unwrap();
            assert!(live.insert(model.to_string()), "{model} started twice");
            let mut peak = self.peak.lock().unwrap();
            *peak = (*peak).max(live.len());
            self.log.lock().unwrap().push(format!("start {model}"));
        }
        let slow = self.slow_start.lock().unwrap().contains(model);
        if slow {
            self.ready.notified().await;
        }
        Ok(format!("http://{model}"))
    }

    async fn stop(&self, model: &str) -> Result<(), String> {
        if self.fail_stop.lock().unwrap().contains(model) {
            return Err(format!("cannot stop {model}"));
        }
        let hangs = self.hang_stop.lock().unwrap().contains(model);
        if hangs {
            std::future::pending::<()>().await;
        }
        if self.live.lock().unwrap().remove(model) {
            self.log.lock().unwrap().push(format!("stop {model}"));
        }
        Ok(())
    }
}

fn gate(cap: usize) -> (Arc<Fake>, ModelGate) {
    let fake = Arc::new(Fake::default());
    let gate = ModelGate::new(fake.clone(), NonZeroUsize::new(cap).unwrap());
    (fake, gate)
}

type Waiting = JoinHandle<Result<ModelPermit, GateError>>;

fn key(n: u64) -> RequestKey {
    RequestKey {
        at: jiff::Timestamp::from_second(n as i64).unwrap(),
        seq: n,
    }
}

fn wait(gate: &ModelGate, model: &str, at: u64) -> Waiting {
    tokio::spawn(gate.reserve(model, key(at)).admit())
}

async fn idle(gate: &ModelGate) {
    for _ in 0..8 {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        gate.settle().await;
    }
}

#[tokio::test]
async fn a_model_runs_only_while_someone_holds_it() {
    let (fake, gate) = gate(1);
    let permit = gate.reserve("a", key(1)).admit().await.unwrap();
    assert_eq!(permit.base_url(), "http://a");
    assert_eq!(permit.model(), "a");
    drop(permit);
    idle(&gate).await;
    assert_eq!(fake.log(), ["start a", "stop a"]);
}

#[tokio::test]
async fn agents_on_one_model_share_its_container() {
    let (fake, gate) = gate(1);
    let first = gate.reserve("a", key(2)).admit().await.unwrap();
    let second = gate.reserve("a", key(3)).admit().await.unwrap();
    drop(first);
    idle(&gate).await;
    assert_eq!(fake.log(), ["start a"]);
    drop(second);
    idle(&gate).await;
    assert_eq!(fake.log(), ["start a", "stop a"]);
}

#[tokio::test]
async fn a_second_model_waits_for_the_first_to_be_released() {
    let (fake, gate) = gate(1);
    let general = gate.reserve("general", key(4)).admit().await.unwrap();
    let lean = wait(&gate, "leanstral", 18);
    idle(&gate).await;
    assert!(!lean.is_finished());
    drop(general);
    let lean = lean.await.unwrap().unwrap();
    assert_eq!(
        fake.log(),
        ["start general", "stop general", "start leanstral"]
    );
    drop(lean);
}

#[tokio::test]
async fn a_later_request_for_the_running_model_does_not_jump_the_queue() {
    let (_fake, gate) = gate(1);
    let first = gate.reserve("a", key(5)).admit().await.unwrap();
    let other = wait(&gate, "b", 19);
    let late = wait(&gate, "a", 20);
    idle(&gate).await;
    assert!(!other.is_finished());
    assert!(!late.is_finished());
    drop(first);
    let other = other.await.unwrap().unwrap();
    idle(&gate).await;
    assert!(!late.is_finished());
    drop(other);
    drop(late.await.unwrap().unwrap());
}

#[tokio::test]
async fn a_reservation_holds_its_place_until_admitted() {
    let (fake, gate) = gate(1);
    let earlier = gate.reserve("a", key(6));
    let later = wait(&gate, "b", 21);
    idle(&gate).await;
    assert!(!later.is_finished());
    let permit = earlier.admit().await.unwrap();
    assert_eq!(fake.log(), ["start a"]);
    drop(permit);
    drop(later.await.unwrap().unwrap());
}

#[tokio::test]
async fn abandoned_reservations_and_waits_free_their_place() {
    let (_fake, gate) = gate(1);
    let unused = gate.reserve("a", key(7));
    let abandoned = wait(&gate, "b", 22);
    let next = wait(&gate, "c", 23);
    idle(&gate).await;
    abandoned.abort();
    drop(unused);
    drop(next.await.unwrap().unwrap());
}

#[tokio::test]
async fn a_higher_limit_runs_that_many_models() {
    let (fake, gate) = gate(2);
    let _a = gate.reserve("a", key(8)).admit().await.unwrap();
    let _b = gate.reserve("b", key(9)).admit().await.unwrap();
    let third = wait(&gate, "c", 24);
    idle(&gate).await;
    assert!(!third.is_finished());
    assert_eq!(*fake.peak.lock().unwrap(), 2);
}

#[tokio::test]
async fn a_failed_start_is_reported_and_the_queue_moves_on() {
    let (fake, gate) = gate(1);
    fake.fail_start.lock().unwrap().insert("a".into());
    let failed = gate.reserve("a", key(10)).admit().await;
    assert_eq!(
        failed.err(),
        Some(GateError::Start {
            model: "a".into(),
            reason: "cannot start a".into()
        })
    );
    drop(gate.reserve("b", key(11)).admit().await.unwrap());
}

#[tokio::test]
async fn a_failed_stop_never_lets_the_limit_be_exceeded() {
    let (fake, gate) = gate(1);
    fake.fail_stop.lock().unwrap().insert("a".into());
    drop(gate.reserve("a", key(12)).admit().await.unwrap());
    let blocked = gate.reserve("b", key(13)).admit().await;
    assert_eq!(
        blocked.err(),
        Some(GateError::Stop {
            model: "a".into(),
            reason: "cannot stop a".into()
        })
    );
    assert_eq!(*fake.peak.lock().unwrap(), 1);
    fake.fail_stop.lock().unwrap().clear();
    drop(gate.reserve("b", key(14)).admit().await.unwrap());
}

#[tokio::test]
async fn shutdown_stops_everything_and_refuses_new_work() {
    let (fake, gate) = gate(1);
    let held = gate.reserve("a", key(15)).admit().await.unwrap();
    let waiting = wait(&gate, "b", 25);
    idle(&gate).await;
    gate.shutdown().await;
    assert_eq!(waiting.await.unwrap().err(), Some(GateError::Closed));
    assert_eq!(fake.log(), ["start a", "stop a"]);
    drop(held);
    assert_eq!(
        gate.reserve("a", key(16)).admit().await.err(),
        Some(GateError::Closed)
    );
}

#[tokio::test]
async fn dropping_every_handle_stops_the_models() {
    let (fake, gate) = gate(1);
    let held = gate.reserve("a", key(17)).admit().await.unwrap();
    drop(gate);
    drop(held);
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(fake.log(), ["start a", "stop a"]);
}

#[test]
fn the_limit_defaults_to_one_and_rejects_nonsense() {
    assert_eq!(max_containers_from(None).unwrap().get(), 1);
    assert_eq!(max_containers_from(Some(OsStr::new(""))).unwrap().get(), 1);
    assert_eq!(max_containers_from(Some(OsStr::new("3"))).unwrap().get(), 3);
    for bad in ["0", "-1", "two"] {
        assert!(max_containers_from(Some(OsStr::new(bad))).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn entries_are_served_by_key_not_by_arrival() {
    let (fake, gate) = gate(1);
    let held = gate.reserve("x", key(1)).admit().await.unwrap();
    let later = wait(&gate, "b", 30);
    let earlier = wait(&gate, "a", 20);
    idle(&gate).await;
    drop(held);
    let earlier = earlier.await.unwrap().unwrap();
    idle(&gate).await;
    assert!(!later.is_finished());
    drop(earlier);
    drop(later.await.unwrap().unwrap());
    let started: Vec<String> = fake
        .log()
        .into_iter()
        .filter(|l| l.starts_with("start"))
        .collect();
    assert_eq!(started, ["start x", "start a", "start b"]);
}

#[tokio::test]
async fn an_audit_on_the_running_model_does_not_restart_it() {
    let (fake, gate) = gate(1);
    let task = gate.reserve("general", key(1)).admit().await.unwrap();
    let other = wait(&gate, "leanstral", 2);
    idle(&gate).await;
    let (audit, back) = task.lend("general");
    drop(audit.admit().await.unwrap());
    let task = back.admit().await.unwrap();
    assert_eq!(fake.log(), ["start general"]);
    assert!(!other.is_finished());
    drop(task);
    drop(other.await.unwrap().unwrap());
}

#[tokio::test]
async fn a_task_that_lends_its_slot_to_an_auditor_gets_it_back_first() {
    let (fake, gate) = gate(1);
    let task = gate.reserve("general", key(1)).admit().await.unwrap();
    let other = wait(&gate, "leanstral", 2);
    idle(&gate).await;
    let (audit, back) = task.lend("auditor");
    drop(audit.admit().await.unwrap());
    let task = back.admit().await.unwrap();
    assert!(!other.is_finished());
    assert_eq!(
        fake.log(),
        [
            "start general",
            "stop general",
            "start auditor",
            "stop auditor",
            "start general"
        ]
    );
    drop(task);
    drop(other.await.unwrap().unwrap());
}

#[tokio::test]
async fn an_older_request_arriving_late_cannot_deadlock_an_audit() {
    let (_fake, gate) = gate(1);
    let task = gate.reserve("general", key(5)).admit().await.unwrap();
    let older = wait(&gate, "leanstral", 1);
    idle(&gate).await;
    let (audit, back) = task.lend("general");
    drop(older.await.unwrap().unwrap());
    drop(audit.admit().await.unwrap());
    drop(back.admit().await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_failed_stop_refuses_only_the_head() {
    let (fake, gate) = gate(1);
    fake.fail_stop.lock().unwrap().insert("a".into());
    let held = gate.reserve("a", key(1)).admit().await.unwrap();
    let first = wait(&gate, "b", 2);
    let second = wait(&gate, "c", 3);
    idle(&gate).await;
    drop(held);
    assert!(matches!(first.await.unwrap(), Err(GateError::Stop { .. })));
    idle(&gate).await;
    assert!(!second.is_finished());
    fake.fail_stop.lock().unwrap().clear();
    drop(second.await.unwrap().unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_start_that_never_returns_is_abandoned_and_cleaned_up() {
    let (fake, gate) = gate(1);
    fake.hang_start.lock().unwrap().insert("a".into());
    let stuck = wait(&gate, "a", 1);
    tokio::time::sleep(START_TIMEOUT + Duration::from_secs(1)).await;
    assert!(matches!(stuck.await.unwrap(), Err(GateError::Start { .. })));
    idle(&gate).await;
    assert!(fake.live.lock().unwrap().is_empty());
    drop(gate.reserve("b", key(2)).admit().await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn shutdown_does_not_wait_for_a_slow_start() {
    let (fake, gate) = gate(1);
    fake.hang_start.lock().unwrap().insert("a".into());
    let stuck = wait(&gate, "a", 1);
    idle(&gate).await;
    tokio::time::timeout(Duration::from_secs(1), gate.shutdown())
        .await
        .expect("shutdown waited for the start");
    assert_eq!(stuck.await.unwrap().err(), Some(GateError::Closed));
    assert!(fake.live.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_cancelled_while_its_model_starts_leaves_nothing_running() {
    let (fake, gate) = gate(1);
    fake.slow_start.lock().unwrap().insert("a".into());
    let abandoned = wait(&gate, "a", 1);
    idle(&gate).await;
    abandoned.abort();
    idle(&gate).await;
    fake.ready.notify_one();
    idle(&gate).await;
    assert_eq!(fake.log(), ["start a", "stop a"]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_that_never_returns_refuses_the_head_and_keeps_the_limit() {
    let (fake, gate) = gate(1);
    fake.hang_stop.lock().unwrap().insert("a".into());
    drop(gate.reserve("a", key(1)).admit().await.unwrap());
    let blocked = wait(&gate, "b", 2);
    tokio::time::sleep(STOP_TIMEOUT * 3).await;
    assert!(matches!(
        blocked.await.unwrap(),
        Err(GateError::Stop { .. })
    ));
    assert_eq!(*fake.peak.lock().unwrap(), 1);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]
    #[test]
    fn limit_order_and_teardown_hold_for_any_interleaving(
        cap in 1usize..3,
        ops in proptest::collection::vec((0u8..3, 0usize..8), 1..40),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let (fake, gate) = gate(cap);
            let granted = Arc::new(Mutex::new(Vec::new()));
            let mut waiting: Vec<(usize, Waiting)> = Vec::new();
            let mut held: Vec<ModelPermit> = Vec::new();
            let mut next = 0usize;
            for (kind, n) in ops {
                match kind {
                    0 => {
                        let reservation = gate.reserve(&format!("m{}", n % 3), key(next as u64));
                        let granted = granted.clone();
                        let id = next;
                        next += 1;
                        waiting.push((id, tokio::spawn(async move {
                            let permit = reservation.admit().await;
                            if permit.is_ok() {
                                granted.lock().unwrap().push(id);
                            }
                            permit
                        })));
                    }
                    1 if !held.is_empty() => {
                        drop(held.remove(n % held.len()));
                    }
                    2 if !waiting.is_empty() => {
                        waiting.remove(n % waiting.len()).1.abort();
                    }
                    _ => {}
                }
                idle(&gate).await;
                let mut still = Vec::new();
                for (id, handle) in waiting {
                    if handle.is_finished() {
                        held.push(handle.await.unwrap().unwrap());
                    } else {
                        still.push((id, handle));
                    }
                }
                waiting = still;
            }
            while !held.is_empty() || !waiting.is_empty() {
                held.clear();
                idle(&gate).await;
                let mut still = Vec::new();
                for (id, handle) in waiting {
                    if handle.is_finished() {
                        held.push(handle.await.unwrap().unwrap());
                    } else {
                        still.push((id, handle));
                    }
                }
                waiting = still;
            }
            idle(&gate).await;
            let order = granted.lock().unwrap().clone();
            prop_assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
            prop_assert!(*fake.peak.lock().unwrap() <= cap);
            prop_assert!(fake.live.lock().unwrap().is_empty());
            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn whatever_is_queued_is_served_in_key_order(
        keys in proptest::collection::btree_set(1u64..1000, 1..12).prop_map(|s| s.into_iter().collect::<Vec<_>>()).prop_shuffle(),
        models in proptest::collection::vec(0usize..3, 12),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let (_fake, gate) = gate(1);
            let blocker = gate.reserve("blocker", key(0)).admit().await.unwrap();
            let granted = Arc::new(Mutex::new(Vec::new()));
            let waiting: Vec<_> = keys
                .iter()
                .zip(&models)
                .map(|(&at, &model)| {
                    let reservation = gate.reserve(&format!("m{model}"), key(at));
                    let granted = granted.clone();
                    tokio::spawn(async move {
                        let permit = reservation.admit().await.unwrap();
                        granted.lock().unwrap().push(at);
                        drop(permit);
                    })
                })
                .collect();
            idle(&gate).await;
            drop(blocker);
            for handle in waiting {
                handle.await.unwrap();
            }
            let mut sorted = keys.clone();
            sorted.sort_unstable();
            prop_assert_eq!(&*granted.lock().unwrap(), &sorted);
            Ok(())
        })?;
    }
}
