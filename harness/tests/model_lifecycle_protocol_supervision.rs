#![cfg(unix)]

#[path = "model_lifecycle_support/protocol.rs"]
mod protocol;
#[path = "model_lifecycle_support/protocol_contended.rs"]
mod protocol_contended;
#[path = "model_lifecycle_support/protocol_observed.rs"]
mod protocol_observed;
#[path = "model_lifecycle_support/protocol_recovery.rs"]
mod protocol_recovery;

use harness::model_lifecycle::fake::{FakeEventKind, FakeOp, FsRuntime};
use harness::model_lifecycle::{
    run_watchdog, ContainerState, Launch, LifecycleConfig, LifecycleError, ModelKey, ModelLease,
    ModelRuntime, Readiness, Released, WatchdogExit, WatchdogRequest, WatchdogSpawner,
    DOMAIN_LABEL, MANAGED_LABEL, MODEL_LABEL,
};
use protocol::*;
use protocol_contended::*;
use protocol_observed::*;
use protocol_recovery::*;
use std::fs;
use std::panic;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
enum SpawnFailure {
    Unavailable,
    Io,
}

struct FailingSpawner(SpawnFailure);

impl WatchdogSpawner for FailingSpawner {
    fn spawn(&self, _request: &WatchdogRequest) -> Result<(), LifecycleError> {
        Err(match self.0 {
            SpawnFailure::Unavailable => {
                LifecycleError::WatchdogUnavailable("injected".to_string())
            }
            SpawnFailure::Io => LifecycleError::Io(std::io::Error::other("injected")),
        })
    }
}

fn slow_beat_config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_ttl: Duration::from_secs(4),
        heartbeat_interval: Duration::from_secs(1),
        ..config()
    }
}

#[test]
fn c21_periodic_heartbeats_keep_a_short_ttl_container_alive() {
    scenario(|world| {
        let leaser = world.quiet_with(slow_beat_config());
        let spec = spec("short-ttl");
        let lease = acquire(&leaser, &spec);
        thread::sleep(slow_beat_config().heartbeat_ttl * 2);
        assert!(events_of(world.fs(), FakeEventKind::Expired).is_empty());
        assert_eq!(world.id_of(&spec.model), lease.container_id());
        assert!(!lease.is_lost());
    });
}

#[test]
fn c21_heartbeat_precedes_the_first_probe() {
    scenario(|world| {
        let leaser = world.quiet_with(silent_config());
        let created = spec("beat-created");
        let adopted = spec("beat-adopted");
        let planted = world.plant(&adopted, ContainerState::Running);
        for spec in [created, adopted] {
            world.spy.forget();
            let lease = leaser.acquire(&spec).expect("acquire");
            let beat = world.spy.position(FakeOp::Heartbeat).expect("beat");
            let probe = world.spy.position(FakeOp::Probe).expect("probe");
            assert!(beat < probe);
            assert_eq!(world.spy.calls()[beat].arg, lease.container_id());
            discard(lease);
        }
        assert!(world.container(&key("beat-adopted")).expect("kept").id == planted);
    });
}

#[test]
fn c21_heartbeats_repeat_at_the_interval() {
    scenario(|world| {
        let interval = Duration::from_millis(200);
        let leaser = world.quiet_with(LifecycleConfig {
            heartbeat_interval: interval,
            ..config()
        });
        let started = Instant::now();
        let lease = acquire(&leaser, &spec("periodic"));
        eventually("periodic beats arrive", || {
            world.spy.count_for(FakeOp::Heartbeat, lease.container_id()) >= 6
        });
        thread::sleep(Duration::from_secs(1));
        let beats = world.spy.count(FakeOp::Heartbeat);
        let intervals = started.elapsed().as_millis() / interval.as_millis();
        assert!(
            u128::try_from(beats).expect("count") <= intervals * 2 + 3,
            "{beats} beats in {intervals} intervals"
        );
    });
}

#[test]
fn c21_heartbeats_continue_during_the_health_wait() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("warming");
        world
            .fs()
            .set_readiness(Readiness::NotReady("warming".to_string()));
        world.fs().pause(FakeOp::Probe);
        let pending = Pending::start(move || leaser.acquire(&spec));
        eventually("the acquire is inside a probe", || {
            !world.fs().waiting(FakeOp::Probe).is_empty()
        });
        let before = world.spy.count(FakeOp::Heartbeat);
        eventually("beats arrive while the probe blocks", || {
            world.spy.count(FakeOp::Heartbeat) >= before + 4
        });
        pending.assert_blocked("acquire inside a probe");
        world.fs().set_readiness(Readiness::Ready);
        world.fs().resume(FakeOp::Probe);
        pending.finish("acquire").expect("acquire");
    });
}

#[test]
fn c21_heartbeats_need_no_async_runtime_progress() {
    scenario(|world| {
        let leaser = world.quiet();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let lease = acquire(&leaser, &spec("blocked-executor"));
            let before = world.spy.count(FakeOp::Heartbeat);
            eventually("beats arrive while the executor is blocked", || {
                world.spy.count(FakeOp::Heartbeat) >= before + 4
            });
            discard(lease);
        });
    });
}

#[test]
fn c21_release_joins_the_heartbeat_and_none_starts_afterwards() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("joined");
        let lease = acquire(&leaser, &spec);
        world.fs().pause(FakeOp::Heartbeat);
        eventually("a heartbeat is in flight", || {
            !world.fs().waiting(FakeOp::Heartbeat).is_empty()
        });
        let pending = Pending::start(move || lease.release());
        pending.assert_blocked("release with a heartbeat in flight");
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.fs().resume(FakeOp::Heartbeat);
        assert_eq!(
            pending.finish("release").expect("release"),
            Released::Stopped
        );
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED * 2);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
    });
}

#[test]
fn c21_no_heartbeat_after_a_still_held_release() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("one-of-two");
        let a = acquire(&leaser, &spec);
        let b = acquire(&leaser, &spec);
        assert_eq!(release(a), Released::StillHeld);
        assert_eq!(release(b), Released::Stopped);
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED * 2);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
    });
}

#[test]
fn c21_expired_reply_during_acquire_replaces_the_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("expired-adoptee");
        let old = world.plant(&spec, ContainerState::Running);
        world.fs().expire(&spec.model.container_name());
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert!(!lease.is_lost());
    });
}

#[test]
fn c21_failed_heartbeats_are_retried() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("flaky-beats");
        world.fs().fail_next(FakeOp::Heartbeat, 1);
        let lease = acquire(&leaser, &spec);
        world.fs().fail_next(FakeOp::Heartbeat, 3);
        let attempts = world.spy.count(FakeOp::Heartbeat);
        let beats = events_of(world.fs(), FakeEventKind::Beat).len();
        eventually("beats recover", || {
            world.spy.count(FakeOp::Heartbeat) >= attempts + 5
                && events_of(world.fs(), FakeEventKind::Beat).len() >= beats + 2
        });
        assert!(!lease.is_lost());
        assert_eq!(world.id_of(&spec.model), lease.container_id());
    });
}

#[test]
fn c22_healthy_lease_is_not_lost_and_failed_calls_do_not_lose_it() {
    scenario(|world| {
        let leaser = world.quiet();
        let lease = acquire(&leaser, &spec("healthy"));
        eventually("beats flow", || world.spy.count(FakeOp::Heartbeat) >= 5);
        assert!(!lease.is_lost());
        world.fs().fail_next(FakeOp::Heartbeat, FOREVER);
        let before = world.spy.count(FakeOp::Heartbeat);
        eventually("failing beats are retried", || {
            world.spy.count(FakeOp::Heartbeat) >= before + 5
        });
        assert!(!lease.is_lost());
    });
}

fn becomes_lost(world: Arc<World>, damage: impl Fn(&World, &ModelKey)) {
    let leaser = world.quiet();
    let spec = spec("doomed");
    let lease = acquire(&leaser, &spec);
    assert!(!lease.is_lost());
    damage(&world, &spec.model);
    eventually("the lease is lost", || lease.is_lost());
    thread::sleep(STAYS_BLOCKED);
    assert!(lease.is_lost());
}

#[test]
fn c22_deleted_container_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            world.fs().delete(&model.container_name());
        });
    });
}

#[test]
fn c22_stopped_container_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            world
                .fs()
                .set_state(&model.container_name(), ContainerState::Stopped);
        });
    });
}

#[test]
fn c22_expired_container_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            world.fs().expire(&model.container_name());
        });
    });
}

#[test]
fn c22_replaced_lease_file_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            let path = world.path(model, "lease");
            fs::rename(&path, world.locks.join("moved-lease")).expect("move lease");
            drop(open_lock(&path));
        });
    });
}

#[test]
fn c22_missing_lease_file_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            fs::rename(world.path(model, "lease"), world.locks.join("moved-lease"))
                .expect("move lease");
        });
    });
}

#[test]
fn c22_new_acquire_repairs_the_model_and_lost_stays_true() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("repaired");
        let lost = acquire(&leaser, &spec);
        world.fs().delete(&spec.model.container_name());
        eventually("the lease is lost", || lost.is_lost());
        let fresh = acquire(&leaser, &spec);
        assert_ne!(fresh.container_id(), lost.container_id());
        assert_eq!(world.id_of(&spec.model), fresh.container_id());
        thread::sleep(STAYS_BLOCKED);
        assert!(lost.is_lost());
        assert!(!fresh.is_lost());
        discard(lost);
        world.assert_held(&spec.model);
        assert_eq!(release(fresh), Released::Stopped);
    });
}

#[test]
fn c23_sweep_of_nothing_is_empty() {
    scenario(|world| {
        let leaser = world.quiet();
        assert!(leaser.sweep().expect("sweep").is_empty());
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c23_sweep_removes_unheld_containers_in_any_state() {
    scenario(|world| {
        let leaser = world.quiet();
        let states = [
            ContainerState::Running,
            ContainerState::Stopped,
            ContainerState::Paused,
            ContainerState::Unknown("odd".to_string()),
        ];
        let mut names = Vec::new();
        for (index, state) in states.into_iter().enumerate() {
            let spec = spec(&format!("orphan-{index}"));
            discard(acquire(&leaser, &spec));
            world.fs().set_state(&spec.model.container_name(), state);
            names.push(spec.model.container_name());
        }
        let planted = spec("orphan-never-locked");
        world.plant(&planted, ContainerState::Running);
        names.push(planted.model.container_name());
        let mut swept = leaser.sweep().expect("sweep");
        swept.sort();
        names.sort();
        assert_eq!(swept, names);
        assert!(world.fs().containers().is_empty());
        for index in 0..4 {
            world.assert_no_record(&key(&format!("orphan-{index}")));
        }
        assert!(leaser.sweep().expect("second sweep").is_empty());
    });
}

#[test]
fn c23_sweep_skips_held_containers() {
    scenario(|world| {
        let leaser = world.quiet();
        let held = spec("sweep-held");
        let orphan = spec("sweep-orphan");
        let lease = acquire(&leaser, &held);
        discard(acquire(&leaser, &orphan));
        assert_eq!(
            leaser.sweep().expect("sweep"),
            vec![orphan.model.container_name()]
        );
        assert_eq!(world.id_of(&held.model), lease.container_id());
        world.assert_held(&held.model);
        assert!(world.container(&orphan.model).is_none());
    });
}

#[test]
fn c23_sweep_skips_a_busy_ctl_without_waiting() {
    scenario(|world| {
        let leaser = world.quiet();
        let busy = spec("sweep-busy");
        let idle = spec("sweep-idle");
        discard(acquire(&leaser, &busy));
        discard(acquire(&leaser, &idle));
        let _ctl = Held::exclusive(&world.path(&busy.model, "ctl"));
        let swept = Pending::start(move || leaser.sweep())
            .finish("sweep with a busy ctl")
            .expect("sweep");
        assert_eq!(swept, vec![idle.model.container_name()]);
        assert!(world.container(&busy.model).is_some());
    });
}

#[test]
fn c23_sweep_considers_only_its_own_correctly_named_containers() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("sweep-strict");
        let owned = world.labels(&spec);
        let mut other_domain = owned.clone();
        other_domain.insert(DOMAIN_LABEL.to_string(), "/elsewhere".to_string());
        let mut unmanaged = owned.clone();
        unmanaged.remove(MANAGED_LABEL);
        let mut garbage = owned.clone();
        garbage.insert(MODEL_LABEL.to_string(), "not a model!".to_string());
        let fs = world.fs();
        fs.insert("misnamed", owned.clone(), ContainerState::Running);
        fs.insert("garbage", garbage, ContainerState::Running);
        fs.insert(
            &spec.model.container_name(),
            unmanaged,
            ContainerState::Running,
        );
        fs.insert("elsewhere", other_domain, ContainerState::Running);
        let before = fs.containers();
        assert!(leaser.sweep().expect("sweep").is_empty());
        assert_eq!(fs.containers(), before);
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c23_sweep_reports_list_failures_and_never_claims_a_failed_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("sweep-failure");
        discard(acquire(&leaser, &spec));
        let id = world.id_of(&spec.model);
        world.fs().fail_next(FakeOp::List, 1);
        assert!(leaser.sweep().is_err());
        world.fs().fail_next(FakeOp::Remove, FOREVER);
        if let Ok(names) = leaser.sweep() {
            assert!(names.is_empty(), "{names:?}");
        }
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

struct Observing {
    inner: Arc<IdleSpawner>,
    spy: Arc<Spy>,
    seen: Mutex<Vec<(WatchdogRequest, usize)>>,
}

impl WatchdogSpawner for Observing {
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
        let ctl = request
            .lock_dir
            .join(format!("{}.ctl", request.model.container_name()));
        assert!(!is_free(&ctl), "watchdog spawned outside ctl");
        locked(&self.seen).push((request.clone(), self.spy.mutations().len()));
        self.inner.spawn(request)
    }
}

#[test]
fn c24_watchdog_is_confirmed_before_any_mutation() {
    scenario(|world| {
        let spawner = Arc::new(Observing {
            inner: world.idle_spawner(),
            spy: Arc::clone(&world.spy),
            seen: Mutex::default(),
        });
        let leaser = world.leaser_with(config(), spawner.clone(), world.real_timer());
        let spec = spec("ordered");
        let old = world.plant(&spec, ContainerState::Stopped);
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        let seen = locked(&spawner.seen).clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, 0, "mutation before the watchdog");
        assert_eq!(seen[0].0, world.request(&spec.model, config()));
    });
}

#[test]
fn c24_watchdog_is_confirmed_before_a_pending_record_is_completed() {
    scenario(|world| {
        let spec = spec("ordered-record");
        let old = leave_pending_record(&world, &world.quiet(), &spec);
        for file in locked(&world.idle).drain(..) {
            fs4::FileExt::unlock(&file).expect("release idle watchdog");
        }
        let spawner = Arc::new(Observing {
            inner: world.idle_spawner(),
            spy: Arc::clone(&world.spy),
            seen: Mutex::default(),
        });
        let leaser = world.leaser_with(config(), spawner.clone(), world.real_timer());
        world.spy.forget();
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        let seen = locked(&spawner.seen).clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, 0, "mutation before the watchdog");
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
    });
}

#[test]
fn c24_held_watchdog_lock_means_no_spawn() {
    scenario(|world| {
        let spawner = Arc::new(NoopSpawner::default());
        let leaser = world.leaser_with(config(), spawner.clone(), world.real_timer());
        let spec = spec("already-watched");
        let _watchdog = Held::exclusive(&world.path(&spec.model, "watchdog"));
        let lease = acquire(&leaser, &spec);
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 0);
        release(lease);
    });
}

fn assert_unavailable(world: &World, spawner: Arc<dyn WatchdogSpawner>, name: &str) {
    let leaser = world.leaser_with(config(), spawner, world.real_timer());
    let spec = spec(name);
    world.plant(&spec, ContainerState::Stopped);
    world.spy.forget();
    let result = leaser.acquire(&spec);
    assert!(
        matches!(result, Err(LifecycleError::WatchdogUnavailable(_))),
        "{result:?}"
    );
    assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
    assert!(world.container(&spec.model).is_some());
    world.assert_unheld(&spec.model);
    assert!(is_free(&world.path(&spec.model, "ctl")));
}

#[test]
fn c24_spawn_error_fails_watchdog_unavailable_without_mutation() {
    scenario(|world| {
        assert_unavailable(
            &world,
            Arc::new(FailingSpawner(SpawnFailure::Unavailable)),
            "spawn-unavailable",
        );
        assert_unavailable(
            &world,
            Arc::new(FailingSpawner(SpawnFailure::Io)),
            "spawn-io",
        );
    });
}

#[test]
fn c24_spawn_without_a_held_lock_fails_watchdog_unavailable() {
    scenario(|world| {
        let spawner = Arc::new(NoopSpawner::default());
        assert_unavailable(&world, spawner.clone(), "spawn-noop");
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn c24_unavailable_watchdog_leaves_other_holders_alone() {
    scenario(|world| {
        let spec = spec("survivor");
        let holder = acquire(&world.quiet(), &spec);
        for file in locked(&world.idle).drain(..) {
            fs4::FileExt::unlock(&file).expect("kill idle watchdog");
        }
        let broken = world.leaser_with(
            config(),
            Arc::new(FailingSpawner(SpawnFailure::Unavailable)),
            world.real_timer(),
        );
        let result = broken.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::WatchdogUnavailable(_))),
            "{result:?}"
        );
        assert_eq!(world.id_of(&spec.model), holder.container_id());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_held(&spec.model);
    });
}

#[test]
fn c24_at_most_one_watchdog_per_model_and_a_new_one_after_it_exits() {
    scenario(|world| {
        let (leaser, spawner) = world.live();
        let spec = spec("single-watchdog");
        let watchdog = world.path(&spec.model, "watchdog");
        let leases: Vec<ModelLease> = thread::scope(|scope| {
            let workers: Vec<_> = (0..5)
                .map(|_| scope.spawn(|| acquire(&leaser, &spec)))
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("worker"))
                .collect()
        });
        assert_eq!(spawner.spawned(), 1);
        assert!(!is_free(&watchdog));
        drop(leases);
        eventually("the watchdog exits", || is_free(&watchdog));
        let again = acquire(&leaser, &spec);
        assert_eq!(spawner.spawned(), 2);
        assert!(!is_free(&watchdog));
        release(again);
    });
}

#[test]
fn c25_held_lock_returns_already_running_without_ready() {
    scenario(|world| {
        let model = key("second-dog");
        let _watchdog = Held::exclusive(&world.path(&model, "watchdog"));
        let dog = world.watch(world.request(&model, config()));
        let readies = Arc::clone(&dog.readies);
        let result = dog.done.finish("second watchdog");
        assert!(
            matches!(result, Ok(WatchdogExit::AlreadyRunning)),
            "{result:?}"
        );
        assert_eq!(readies.load(Ordering::SeqCst), 0);
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c25_ready_is_called_once_after_locking_and_without_ctl() {
    scenario(|world| {
        let model = key("ready-dog");
        let ctl = Held::exclusive(&world.path(&model, "ctl"));
        let _holder = Held::shared(&world.path(&model, "lease"));
        let request = world.request(&model, config());
        let spy = Arc::clone(&world.spy);
        let timer = world.real_timer();
        let path = world.path(&model, "watchdog");
        let observations = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&observations);
        let handle = thread::spawn(move || {
            let _ = run_watchdog(&request, &*spy, &*timer, &mut || {
                locked(&seen).push(!is_free(&path));
            });
        });
        eventually("ready is called while ctl is busy", || {
            assert!(
                !handle.is_finished() || !locked(&observations).is_empty(),
                "watchdog ended before ready"
            );
            !locked(&observations).is_empty()
        });
        locked(&world.threads).push(handle);
        drop(ctl);
        eventually("the watchdog works", || {
            world.spy.count(FakeOp::Inspect) >= 5
        });
        assert_eq!(*locked(&observations), vec![true]);
    });
}

#[test]
fn c25_simultaneous_watchdogs_yield_exactly_one() {
    scenario(|world| {
        let model = key("contended-dog");
        let holder = Held::shared(&world.path(&model, "lease"));
        let mut waiting: Vec<Dog> = (0..4)
            .map(|_| world.watch(world.request(&model, config())))
            .collect();
        let mut finished = 0;
        eventually("three watchdogs give way", || {
            waiting.retain(|dog| match dog.done.done.try_recv() {
                Ok(Ok(result)) => {
                    assert!(
                        matches!(result, Ok(WatchdogExit::AlreadyRunning)),
                        "{result:?}"
                    );
                    assert_eq!(dog.readies.load(Ordering::SeqCst), 0);
                    finished += 1;
                    false
                }
                Ok(Err(payload)) => panic::resume_unwind(payload),
                Err(_) => true,
            });
            finished == 3
        });
        let survivor = waiting.pop().expect("one survivor");
        eventually("the survivor is ready", || {
            survivor.readies.load(Ordering::SeqCst) == 1
        });
        drop(holder);
        survivor.assert_finished();
    });
}

#[test]
fn c26_heartbeats_while_held_then_removes_and_finishes() {
    scenario(|world| {
        let spec = spec("guarded");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let interval = Duration::from_millis(200);
        let started = Instant::now();
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                heartbeat_interval: interval,
                ..config()
            },
        ));
        dog.running_until("the watchdog beats repeatedly", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 5
        });
        let beats = world.spy.count(FakeOp::Heartbeat);
        let intervals = started.elapsed().as_millis() / interval.as_millis();
        assert!(
            u128::try_from(beats).expect("count") <= intervals * 2 + 3,
            "{beats} beats in {intervals} intervals"
        );
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        drop(holder);
        dog.assert_finished();
        assert!(world.container(&spec.model).is_none());
        assert!(is_free(&world.path(&spec.model, "watchdog")));
        assert!(is_free(&world.path(&spec.model, "ctl")));
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c26_never_waits_on_the_lease_lock() {
    scenario(|world| {
        let spec = spec("frozen-holder");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::exclusive(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, config()));
        dog.running_until("the watchdog beats", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 3
        });
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_held_container_that_is_not_running_is_neither_beaten_nor_removed() {
    scenario(|world| {
        for (index, state) in [
            ContainerState::Stopped,
            ContainerState::Paused,
            ContainerState::Unknown("odd".to_string()),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = spec(&format!("held-idle-{index}"));
            world.plant(&spec, state);
            world.spy.forget();
            let holder = Held::shared(&world.path(&spec.model, "lease"));
            let dog = world.watch(world.request(&spec.model, config()));
            dog.running_until("the watchdog inspects", || {
                world.spy.count(FakeOp::Inspect) >= 10
            });
            assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
            drop(holder);
            dog.assert_finished();
            assert!(world.container(&spec.model).is_none());
        }
    });
}

#[test]
fn c26_periodic_heartbeats_keep_a_held_short_ttl_container_alive() {
    scenario(|world| {
        let spec = spec("watched-ttl");
        let config = slow_beat_config();
        let launch = Launch::plan(&world.domain(), &spec, &config).expect("plan launch");
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        world.fs().run(&launch).expect("run");
        let id = world.id_of(&spec.model);
        let dog = world.watch(world.request(&spec.model, config.clone()));
        thread::sleep(config.heartbeat_ttl * 2);
        dog.assert_running();
        assert!(events_of(world.fs(), FakeEventKind::Expired).is_empty());
        assert_eq!(world.id_of(&spec.model), id);
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_failed_calls_while_held_are_retried() {
    scenario(|world| {
        for (index, op) in [FakeOp::Inspect, FakeOp::Heartbeat].into_iter().enumerate() {
            let spec = spec(&format!("held-retry-{index}"));
            let id = world.plant(&spec, ContainerState::Running);
            let holder = Held::shared(&world.path(&spec.model, "lease"));
            world.spy.forget();
            world.fs().fail_next(op, FOREVER);
            let dog = world.watch(world.request(&spec.model, config()));
            dog.running_until("the watchdog retries", || world.spy.count(op) >= 5);
            assert_eq!(world.spy.count(FakeOp::Remove), 0);
            world.fs().fail_next(op, 0);
            let beats = events_of(world.fs(), FakeEventKind::Beat).len();
            dog.running_until("beats recover", || {
                events_of(world.fs(), FakeEventKind::Beat).len() >= beats + 2
            });
            assert_eq!(world.id_of(&spec.model), id);
            drop(holder);
            dog.assert_finished();
        }
    });
}

#[test]
fn c26_unheld_containers_in_any_state_are_removed_without_heartbeat() {
    scenario(|world| {
        for (index, state) in [
            None,
            Some(ContainerState::Running),
            Some(ContainerState::Stopped),
            Some(ContainerState::Paused),
            Some(ContainerState::Unknown("odd".to_string())),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = spec(&format!("unheld-{index}"));
            if let Some(state) = state {
                world.plant(&spec, state);
            }
            world
                .watch(world.request(&spec.model, config()))
                .assert_finished();
            assert!(world.container(&spec.model).is_none(), "{index}");
            assert!(is_free(&world.path(&spec.model, "watchdog")));
            world.assert_no_record(&spec.model);
        }
        assert_eq!(world.spy.count(FakeOp::Heartbeat), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 0);
    });
}

#[test]
fn c26_retries_failed_removals_and_inspections() {
    scenario(|world| {
        for (index, op) in [FakeOp::Remove, FakeOp::Inspect].into_iter().enumerate() {
            let spec = spec(&format!("retry-{index}"));
            world.plant(&spec, ContainerState::Running);
            world.spy.forget();
            world.fs().fail_next(op, 4);
            world
                .watch(world.request(&spec.model, config()))
                .assert_finished();
            assert!(world.spy.count(op) >= 5, "{op:?}");
            assert!(world.container(&spec.model).is_none());
            world.assert_no_record(&spec.model);
        }
    });
}

#[test]
fn c26_never_returns_while_the_container_may_remain() {
    scenario(|world| {
        for (index, op) in [FakeOp::Remove, FakeOp::Inspect].into_iter().enumerate() {
            let spec = spec(&format!("persist-{index}"));
            let id = world.plant(&spec, ContainerState::Running);
            world.spy.forget();
            world.fs().fail_next(op, FOREVER);
            let dog = world.watch(world.request(&spec.model, config()));
            dog.running_until("the watchdog keeps retrying", || world.spy.count(op) >= 8);
            assert!(!is_free(&world.path(&spec.model, "watchdog")));
            assert_eq!(world.id_of(&spec.model), id);
            world.fs().fail_next(op, 0);
            dog.assert_finished();
            assert!(world.container(&spec.model).is_none());
        }
    });
}

#[test]
fn c26_never_returns_while_a_removal_record_may_remain() {
    scenario(|world| {
        let spec = spec("lying-watchdog");
        let id = world.plant(&spec, ContainerState::Running);
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        let dog = world.watch(world.request(&spec.model, config()));
        dog.running_until("the watchdog keeps retrying", || {
            world.spy.count_for(FakeOp::Remove, &id) >= 5
        });
        world.assert_record(&spec.model, &id);
        world.spy.remove_lies.store(false, Ordering::SeqCst);
        dog.assert_finished();
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c26_releases_its_lock_only_under_ctl_and_retries_lock_timeouts() {
    scenario(|world| {
        let spec = spec("ctl-bound");
        let ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                lock_timeout: Duration::from_millis(100),
                ..config()
            },
        ));
        dog.running_until("the watchdog is ready", || {
            dog.readies.load(Ordering::SeqCst) == 1
        });
        thread::sleep(STAYS_BLOCKED * 2);
        dog.assert_running();
        assert!(!is_free(&world.path(&spec.model, "watchdog")));
        assert!(world.spy.mutations().is_empty());
        drop(ctl);
        dog.assert_finished();
        assert!(is_free(&world.path(&spec.model, "watchdog")));
    });
}

#[test]
fn c26_concurrent_acquire_and_release_never_deadlock_the_watchdog() {
    scenario(|world| {
        let spawner = world.thread_spawner();
        let eager = LifecycleConfig {
            poll_interval: Duration::from_millis(1),
            ..config()
        };
        let leaser = world.leaser_with(eager, spawner.clone(), world.real_timer());
        let spec = spec("churn");
        let watchdog = world.path(&spec.model, "watchdog");
        thread::scope(|scope| {
            for worker in 0..4 {
                let (leaser, spec, watchdog, world) = (&leaser, &spec, &watchdog, &world);
                scope.spawn(move || {
                    for round in 0..10 {
                        let lease = acquire(leaser, spec);
                        assert!(!is_free(watchdog), "held lease without watchdog");
                        assert_eq!(world.id_of(&spec.model), lease.container_id());
                        if (worker + round) % 2 == 0 {
                            discard(lease);
                        } else {
                            release(lease);
                        }
                    }
                });
            }
        });
        eventually("everything is cleaned up", || {
            world.container(&spec.model).is_none() && is_free(&watchdog)
        });
        assert!(spawner.spawned() >= 1);
        assert_events_alternate(&world.fs().events());
    });
}

struct HeldThenErrs {
    inner: Arc<IdleSpawner>,
}

impl WatchdogSpawner for HeldThenErrs {
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
        self.inner.spawn(request)?;
        Err(LifecycleError::WatchdogUnavailable(
            "the watchdog exited before it was ready".to_string(),
        ))
    }
}

#[test]
fn c24_spawn_error_is_forgiven_when_another_watchdog_holds_the_lock() {
    scenario(|world| {
        let spawner = Arc::new(HeldThenErrs {
            inner: world.idle_spawner(),
        });
        let leaser = world.leaser_with(config(), spawner, world.real_timer());
        let spec = spec("orphan-watchdog");
        let lease = acquire(&leaser, &spec);
        assert!(!is_free(&world.path(&spec.model, "watchdog")));
        assert_eq!(release(lease), Released::Stopped);
    });
}

#[test]
fn c26_beats_at_the_interval_even_when_the_poll_interval_is_longer() {
    scenario(|world| {
        let spec = spec("slow-poll");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                poll_interval: Duration::from_secs(3600),
                ..config()
            },
        ));
        dog.running_until("the watchdog beats repeatedly", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 4
        });
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_a_tiny_heartbeat_interval_does_not_spin_the_watchdog() {
    scenario(|world| {
        let spec = spec("tiny-interval");
        world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let started = Instant::now();
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                heartbeat_interval: Duration::from_nanos(1),
                poll_interval: Duration::from_secs(3600),
                ..config()
            },
        ));
        dog.running_until("the watchdog beats repeatedly", || {
            world.spy.count(FakeOp::Heartbeat) >= 3
        });
        thread::sleep(STAYS_BLOCKED);
        let rounds = u128::try_from(world.spy.count(FakeOp::Inspect)).expect("count");
        let limit = started.elapsed().as_millis() / 10 + 3;
        assert!(rounds <= limit, "{rounds} rounds, limit {limit}");
        drop(holder);
        dog.assert_finished();
    });
}

fn slow_dog_config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_interval: Duration::from_secs(150),
        ..config()
    }
}

#[test]
fn c26_the_watchdog_follows_the_configuration_of_a_later_acquire() {
    scenario(|world| {
        let spec = spec("reconfigured");
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, slow_dog_config()));
        dog.running_until("the watchdog is ready", || {
            dog.readies.load(Ordering::SeqCst) == 1
        });
        let leaser = world.quiet_with(LifecycleConfig {
            heartbeat_interval: Duration::from_millis(50),
            ..config()
        });
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        discard(lease);
        let before = world.spy.count_for(FakeOp::Heartbeat, &id);
        dog.running_until("the watchdog adopts the shorter interval", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= before + 6
        });
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_a_refused_acquire_does_not_reconfigure_the_watchdog() {
    scenario(|world| {
        let spec = spec("refused");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, slow_dog_config()));
        dog.running_until("the first beat", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 1
        });
        let leaser = world.quiet_with(LifecycleConfig {
            heartbeat_interval: Duration::from_millis(50),
            stop_grace: Duration::from_secs(2),
            ..config()
        });
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::SpecConflict { .. })),
            "{result:?}"
        );
        thread::sleep(STAYS_BLOCKED);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &id), 1);
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_an_unreadable_published_configuration_is_ignored() {
    scenario(|world| {
        let spec = spec("garbled");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let foreign = world
            .request(&key("another-model"), slow_dog_config())
            .to_args()
            .join("\0");
        let published = world.path(&spec.model, "config");
        fs::write(&published, "garbage").expect("write");
        let dog = world.watch(world.request(&spec.model, config()));
        for contents in ["garbage".to_string(), foreign] {
            fs::write(&published, contents).expect("write");
            let before = world.spy.count_for(FakeOp::Heartbeat, &id);
            dog.running_until("the watchdog keeps its own interval", || {
                world.spy.count_for(FakeOp::Heartbeat, &id) >= before + 4
            });
        }
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c22_acquire_fails_when_the_lease_file_is_replaced_during_the_probe() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("swapped");
        let lease_file = world.path(&spec.model, "lease");
        let moved = world.locks.join("moved-lease");
        *locked(&world.spy.probe_hook) = Some(Box::new(move |_: &FsRuntime| {
            fs::rename(&lease_file, &moved).expect("move lease");
        }));
        let result = leaser.acquire(&spec);
        assert!(matches!(result, Err(LifecycleError::Io(_))), "{result:?}");
        assert_eq!(world.container(&spec.model), None);
    });
}

#[test]
fn c23_sweep_ignores_a_listed_container_that_vanishes_before_inspection() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("vanishing");
        world.plant(&spec, ContainerState::Running);
        world.fs().pause(FakeOp::Inspect);
        let pending = Pending::start(move || leaser.sweep());
        eventually("the sweep inspects the candidate", || {
            !world.fs().waiting(FakeOp::Inspect).is_empty()
        });
        world.fs().delete(&spec.model.container_name());
        world.fs().resume(FakeOp::Inspect);
        let swept = pending.finish("sweep").expect("sweep");
        assert!(swept.is_empty(), "{swept:?}");
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
    });
}
