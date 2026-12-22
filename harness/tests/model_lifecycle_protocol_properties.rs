#![cfg(unix)]

#[path = "model_lifecycle_support/protocol.rs"]
mod protocol;

use harness::model_lifecycle::fake::{FakeEventKind, FakeOp};
use harness::model_lifecycle::{
    ContainerState, HealthProbe, Heartbeat, Launch, ModelLease, ModelRuntime, MonotonicTimer,
    Readiness, Released, RuntimeError, Timer, DOMAIN_LABEL,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, TestRunner};
use protocol::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

const PROPERTY_LIMIT: Duration = Duration::from_secs(400);

fn raw_launch(name: &str, domain: &str, ttl: Duration) -> Launch {
    Launch {
        name: name.to_string(),
        image: "image".to_string(),
        labels: BTreeMap::from([(DOMAIN_LABEL.to_string(), domain.to_string())]),
        port: 8080,
        env: BTreeMap::new(),
        volumes: Vec::new(),
        devices: Vec::new(),
        command: vec!["serve".to_string()],
        heartbeat_ttl: ttl,
        stop_grace: Duration::from_secs(1),
    }
}

#[test]
fn fake_runtime_controls_edit_stored_containers() {
    scenario(|world| {
        let fs = world.fs();
        assert!(fs.containers().is_empty());
        let labels = BTreeMap::from([("a".to_string(), "b".to_string())]);
        let first = fs.insert("one", labels.clone(), ContainerState::Running);
        let second = fs.insert("two", BTreeMap::new(), ContainerState::Stopped);
        assert_ne!(first, second);
        assert_eq!(fs.containers().len(), 2);
        let one = fs.container("one").expect("one");
        assert_eq!(one.id, first);
        assert_eq!(one.labels, labels);
        assert!(one.endpoint.is_some());
        assert_eq!(fs.container("two").expect("two").endpoint, None);
        fs.unpublish("one");
        assert_eq!(fs.container("one").expect("one").endpoint, None);
        fs.set_state("two", ContainerState::Paused);
        assert_eq!(
            fs.container("two").expect("two").state,
            ContainerState::Paused
        );
        fs.set_state("two", ContainerState::Unknown("odd".to_string()));
        assert_eq!(
            fs.container("two").expect("two").state,
            ContainerState::Unknown("odd".to_string())
        );
        fs.delete("one");
        assert_eq!(fs.container("one"), None);
        assert!(fs.events().is_empty());
    });
}

#[test]
fn fake_runtime_records_run_beat_expiry_and_removal() {
    scenario(|world| {
        let fs = world.fs();
        let launch = raw_launch("one", "domain", Duration::from_secs(600));
        fs.run(&launch).expect("run");
        assert!(matches!(fs.run(&launch), Err(RuntimeError::NameInUse(_))));
        let id = fs.container("one").expect("one").id;
        assert_eq!(fs.list("domain").expect("list"), vec!["one".to_string()]);
        assert!(fs.list("other").expect("list").is_empty());
        assert_eq!(fs.heartbeat(&id).expect("beat"), Heartbeat::Alive);
        fs.expire("one");
        assert_eq!(fs.heartbeat(&id).expect("beat"), Heartbeat::Expired);
        fs.remove(&id, Duration::from_secs(1)).expect("remove");
        assert_eq!(fs.heartbeat(&id).expect("beat"), Heartbeat::Gone);
        let kinds: Vec<FakeEventKind> = fs.events().iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            vec![
                FakeEventKind::Ran,
                FakeEventKind::Beat,
                FakeEventKind::Removed
            ]
        );
    });
}

#[test]
fn fake_runtime_injects_failures_and_store_identity() {
    scenario(|world| {
        let fs = world.fs();
        fs.set_store_identity("store-x");
        fs.fail_next(FakeOp::StoreIdentity, 2);
        assert!(fs.store_identity().is_err());
        assert!(fs.store_identity().is_err());
        assert_eq!(fs.store_identity().expect("identity"), "store-x");
        fs.fail_next(FakeOp::Inspect, FOREVER);
        assert!(fs.inspect("one").is_err());
        fs.fail_next(FakeOp::Inspect, 0);
        assert_eq!(fs.inspect("one").expect("inspect"), None);
    });
}

#[test]
fn fake_runtime_pauses_resumes_and_reports_waiters() {
    scenario(|world| {
        let fs = world.fs().clone();
        fs.pause(FakeOp::List);
        let other = fs.clone();
        let blocked = Pending::start(move || other.list("domain").expect("list"));
        eventually("the list call waits", || {
            fs.waiting(FakeOp::List) == vec![std::process::id()]
        });
        assert!(fs.waiting(FakeOp::Run).is_empty());
        blocked.assert_blocked("paused list");
        fs.resume(FakeOp::List);
        assert!(blocked.finish("resumed list").is_empty());
        assert!(fs.waiting(FakeOp::List).is_empty());
    });
}

#[test]
fn fake_runtime_probe_answers_from_readiness_and_endpoints() {
    scenario(|world| {
        let fs = world.fs();
        let model = key("probed");
        fs.insert("one", BTreeMap::new(), ContainerState::Running);
        let endpoint = fs
            .container("one")
            .and_then(|record| record.endpoint)
            .expect("endpoint");
        assert_eq!(fs.probe(endpoint, &model), Readiness::Ready);
        for readiness in [
            Readiness::NotReady("loading".to_string()),
            Readiness::ModelMissing,
            Readiness::Ready,
        ] {
            fs.set_readiness(readiness.clone());
            assert_eq!(fs.probe(endpoint, &model), readiness);
        }
        let silent = SocketAddr::from(([127, 0, 0, 1], 1));
        assert!(matches!(fs.probe(silent, &model), Readiness::NotReady(_)));
        fs.set_state("one", ContainerState::Stopped);
        assert!(matches!(fs.probe(endpoint, &model), Readiness::NotReady(_)));
        fs.set_state("one", ContainerState::Running);
        fs.unpublish("one");
        assert!(matches!(fs.probe(endpoint, &model), Readiness::NotReady(_)));
    });
}

#[derive(Debug, Clone)]
enum Op {
    Acquire { model: usize, leaser: usize },
    Release { pick: usize },
    Drop { pick: usize },
    Sweep,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..3_usize, 0..2_usize)
            .prop_map(|(model, leaser)| Op::Acquire { model, leaser }),
        3 => any::<usize>().prop_map(|pick| Op::Release { pick }),
        2 => any::<usize>().prop_map(|pick| Op::Drop { pick }),
        1 => Just(Op::Sweep),
    ]
}

fn follow_reference_model(world: &World, ops: &[Op]) {
    let leasers = [world.quiet(), world.quiet()];
    let specs = [spec("prop-a"), spec("prop-b"), spec("prop-c")];
    let mut containers: [Option<String>; 3] = [None, None, None];
    let mut retired: BTreeSet<String> = BTreeSet::new();
    let mut leases: Vec<(usize, ModelLease)> = Vec::new();
    for op in ops {
        match *op {
            Op::Acquire { model, leaser } => {
                let lease = acquire(&leasers[leaser], &specs[model]);
                let id = lease.container_id().to_string();
                match &containers[model] {
                    Some(existing) => assert_eq!(&id, existing),
                    None => assert!(!retired.contains(&id), "removed ID returned"),
                }
                containers[model] = Some(id);
                leases.push((model, lease));
            }
            Op::Release { pick } if !leases.is_empty() => {
                let (model, lease) = leases.swap_remove(pick % leases.len());
                let others = leases.iter().any(|(other, _)| *other == model);
                if others {
                    assert_eq!(release(lease), Released::StillHeld);
                } else {
                    assert_eq!(release(lease), Released::Stopped);
                    retired.extend(containers[model].take());
                }
            }
            Op::Drop { pick } if !leases.is_empty() => {
                discard(leases.swap_remove(pick % leases.len()));
            }
            Op::Release { .. } | Op::Drop { .. } => {}
            Op::Sweep => {
                let mut expected = Vec::new();
                for model in 0..3 {
                    let held = leases.iter().any(|(other, _)| *other == model);
                    if !held && containers[model].is_some() {
                        retired.extend(containers[model].take());
                        expected.push(specs[model].model.container_name());
                    }
                }
                expected.sort();
                let mut swept = leasers[0].sweep().expect("sweep");
                swept.sort();
                assert_eq!(swept, expected);
            }
        }
        for model in 0..3 {
            let key = &specs[model].model;
            let record = world.container(key);
            assert_eq!(
                record.as_ref().map(|record| record.id.clone()),
                containers[model],
                "model {model} after {op:?}"
            );
            let held = leases.iter().any(|(other, _)| *other == model);
            assert_eq!(!is_free(&world.path(key, "lease")), held);
            assert!(is_free(&world.path(key, "ctl")));
            world.assert_no_record(key);
        }
    }
    drop(leases);
    leasers[1].sweep().expect("final sweep");
    assert!(world.fs().containers().is_empty());
    assert_events_alternate(&world.fs().events());
}

fn interleave_with_watchdogs(world: &World, scripts: &[Vec<Op>]) {
    let (leaser, _) = world.live();
    let specs = [spec("race-a"), spec("race-b"), spec("race-c")];
    thread::scope(|scope| {
        for script in scripts {
            let (leaser, specs) = (&leaser, &specs);
            scope.spawn(move || {
                let mut leases: Vec<(usize, ModelLease)> = Vec::new();
                for op in script {
                    match *op {
                        Op::Acquire { model, .. } => {
                            leases.push((model, acquire(leaser, &specs[model])));
                        }
                        Op::Release { pick } if !leases.is_empty() => {
                            release(leases.swap_remove(pick % leases.len()).1);
                        }
                        Op::Drop { pick } if !leases.is_empty() => {
                            discard(leases.swap_remove(pick % leases.len()));
                        }
                        Op::Release { .. } | Op::Drop { .. } => {}
                        Op::Sweep => {
                            leaser.sweep().expect("sweep");
                        }
                    }
                    for (model, lease) in &leases {
                        assert_eq!(world.id_of(&specs[*model].model), lease.container_id());
                    }
                }
            });
        }
    });
    eventually("all containers and watchdogs are gone", || {
        world.fs().containers().is_empty()
            && specs
                .iter()
                .all(|spec| is_free(&world.path(&spec.model, "watchdog")))
    });
    assert_events_alternate(&world.fs().events());
}

fn check_property<S>(parent: &Path, cases: u32, strategy: S, property: impl Fn(&World, S::Value))
where
    S: Strategy,
{
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let case = AtomicUsize::new(0);
    let outcome = runner.run(&strategy, |value| {
        let root = parent.join(format!("case-{}", case.fetch_add(1, Ordering::SeqCst)));
        let world = World::new(&root);
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            property(&world, value);
            world.spy.assert_no_violations();
        }));
        world.teardown();
        match result {
            Ok(()) => Ok(()),
            Err(payload) => {
                let reason = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("property panicked");
                Err(TestCaseError::fail(reason.to_string()))
            }
        }
    });
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

#[test]
fn c8_c18_c19_c23_random_interleavings_match_the_reference_model() {
    scenario_within(PROPERTY_LIMIT, |world| {
        check_property(
            &world.root,
            24,
            prop::collection::vec(op(), 1..20),
            |world, ops| follow_reference_model(world, &ops),
        );
    });
}

#[test]
fn c8_c26_random_concurrent_interleavings_with_watchdogs_keep_invariants() {
    scenario_within(PROPERTY_LIMIT, |world| {
        check_property(
            &world.root,
            12,
            prop::collection::vec(prop::collection::vec(op(), 1..8), 2..4),
            |world, scripts| interleave_with_watchdogs(world, &scripts),
        );
    });
}

#[test]
fn fake_runtime_inspects_by_name_or_id() {
    scenario(|world| {
        let fs = world.fs();
        let id = fs.insert("one", BTreeMap::new(), ContainerState::Running);
        let by_name = fs.inspect("one").expect("inspect").expect("by name");
        let by_id = fs.inspect(&id).expect("inspect").expect("by id");
        assert_eq!(by_id, by_name);
        assert_eq!(by_id.name, "one");
        fs.delete("one");
        assert_eq!(fs.inspect(&id).expect("inspect"), None);
    });
}

#[test]
fn fake_runtime_reports_an_unreadable_state_file() {
    scenario(|world| {
        let state = world.root.join("fake").join("state.json");
        fs::create_dir(&state).expect("state directory");
        let result = world.fs().inspect("nanna-model-any");
        fs::remove_dir(&state).expect("restore the state path");
        assert!(result.is_err(), "{result:?}");
    });
}

#[test]
fn leaser_and_lease_debug_output_names_what_they_hold() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("debugged");
        let lease = acquire(&leaser, &spec);
        let described = format!("{leaser:?}");
        assert!(described.starts_with("ModelLeaser {"), "{described}");
        assert!(
            described.contains(&world.locks.display().to_string()),
            "{described}"
        );
        let held = format!("{lease:?}");
        assert!(held.starts_with("ModelLease {"), "{held}");
        assert!(held.contains(lease.container_id()), "{held}");
        assert!(held.contains("lost: false"), "{held}");
        assert_eq!(release(lease), Released::Stopped);
    });
}

#[test]
fn default_monotonic_timer_advances_across_a_pause() {
    let timer = MonotonicTimer::default();
    let before = timer.elapsed();
    timer.pause(Duration::from_millis(5));
    assert!(timer.elapsed() >= before + Duration::from_millis(5));
}
