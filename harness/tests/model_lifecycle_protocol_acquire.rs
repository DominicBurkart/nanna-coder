#![cfg(unix)]

#[path = "model_lifecycle_support/protocol.rs"]
mod protocol;
#[path = "model_lifecycle_support/protocol_contended.rs"]
mod protocol_contended;
#[path = "model_lifecycle_support/protocol_observed.rs"]
mod protocol_observed;
#[path = "model_lifecycle_support/protocol_virtual_time.rs"]
mod protocol_virtual_time;

use harness::model_lifecycle::fake::{FakeEventKind, FakeOp, FsRuntime};
use harness::model_lifecycle::{
    ContainerState, LifecycleConfig, LifecycleError, ModelLease, ModelSpec, NamedVolume, Readiness,
    Released, RuntimeError, Timer, DOMAIN_LABEL, MANAGED_LABEL, MODEL_LABEL, SPEC_LABEL,
};
use protocol::*;
use protocol_contended::*;
use protocol_observed::*;
use protocol_virtual_time::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

fn assert_heartbeats_stopped(world: &World) {
    thread::sleep(STAYS_BLOCKED);
    let beats = world.spy.count(FakeOp::Heartbeat);
    thread::sleep(STAYS_BLOCKED * 2);
    assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
}

fn volume(name: &str, target: &str) -> NamedVolume {
    NamedVolume {
        name: name.to_string(),
        target: target.to_string(),
        read_only: false,
    }
}

#[test]
fn c8_leases_of_one_key_share_one_container() {
    scenario(|world| {
        let (first, _) = world.live();
        let (second, _) = world.live();
        let spec = spec("shared");
        let a = acquire(&first, &spec);
        let b = acquire(&second, &spec);
        let c = acquire(&first, &spec);
        for lease in [&b, &c] {
            assert_eq!(lease.container_id(), a.container_id());
            assert_eq!(lease.endpoint(), a.endpoint());
        }
        assert_eq!(world.fs().containers().len(), 1);
        assert_eq!(events_of(world.fs(), FakeEventKind::Ran).len(), 1);
        assert_eq!(release(b), Released::StillHeld);
        assert_eq!(release(a), Released::StillHeld);
        assert!(world.container(&spec.model).is_some());
        assert!(matches!(
            release(c),
            Released::Stopped | Released::AlreadyAbsent
        ));
        assert!(world.fs().containers().is_empty());
    });
}

#[test]
fn c8_different_keys_get_different_containers() {
    scenario(|world| {
        let leaser = world.quiet();
        let a = acquire(&leaser, &spec("alpha"));
        let b = acquire(&leaser, &spec("beta"));
        assert_ne!(a.container_id(), b.container_id());
        assert_ne!(a.endpoint(), b.endpoint());
        assert_eq!(world.fs().containers().len(), 2);
        assert_eq!(release(a), Released::Stopped);
        assert_eq!(world.id_of(&key("beta")), b.container_id());
        assert_eq!(release(b), Released::Stopped);
    });
}

#[test]
fn c8_simultaneous_first_acquires_run_once() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("together");
        let barrier = Barrier::new(8);
        let leases: Vec<ModelLease> = thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        acquire(&leaser, &spec)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("worker"))
                .collect()
        });
        let ids: BTreeSet<&str> = leases.iter().map(ModelLease::container_id).collect();
        assert_eq!(ids.len(), 1);
        assert_eq!(events_of(world.fs(), FakeEventKind::Ran).len(), 1);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
    });
}

#[test]
fn c8_concurrent_acquire_release_never_duplicates_or_deadlocks() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let specs = [spec("left"), spec("right")];
        thread::scope(|scope| {
            for worker in 0..6 {
                let (leaser, specs, world) = (&leaser, &specs, &world);
                scope.spawn(move || {
                    for round in 0..6 {
                        let spec = &specs[(worker + round) % 2];
                        let lease = acquire(leaser, spec);
                        assert_eq!(world.id_of(&spec.model), lease.container_id());
                        if (worker + round) % 3 == 0 {
                            discard(lease);
                        } else {
                            release(lease);
                        }
                    }
                });
            }
        });
        eventually("all containers are removed", || {
            world.fs().containers().is_empty()
        });
        assert_events_alternate(&world.fs().events());
    });
}

#[test]
fn c8_calls_work_on_a_current_thread_runtime() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("current-thread");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let a = acquire(&leaser, &spec);
            let b = acquire(&leaser, &spec);
            assert_eq!(a.container_id(), b.container_id());
            assert_eq!(release(a), Released::StillHeld);
            release(b);
        });
        assert!(world.fs().containers().is_empty());
    });
}

#[test]
fn c9_lease_reports_the_probed_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("identity");
        let lease = acquire(&leaser, &spec);
        let record = world.container(&spec.model).expect("container");
        assert_eq!(record.state, ContainerState::Running);
        assert_eq!(lease.container_id(), record.id);
        assert_eq!(Some(lease.endpoint()), record.endpoint);
        assert_eq!(lease.base_url(), format!("http://{}", lease.endpoint()));
        assert_eq!(lease.model(), &spec.model);
        assert!(!lease.is_lost());
        assert!(
            world
                .spy
                .count_for(FakeOp::Probe, &lease.endpoint().to_string())
                >= 1
        );
        assert!(locked(&world.spy.probed)
            .iter()
            .all(|model| *model == spec.model));
        let calls = world.spy.calls();
        let probe = calls
            .iter()
            .rposition(|call| call.op == FakeOp::Probe)
            .expect("probed");
        assert!(
            calls[probe..].iter().any(|call| call.op == FakeOp::Inspect),
            "no inspection after the last probe"
        );
    });
}

#[test]
fn c9_acquire_waits_until_the_probe_reports_ready() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("slow-start");
        world
            .fs()
            .set_readiness(Readiness::NotReady("loading".to_string()));
        let pending = Pending::start(move || leaser.acquire(&spec));
        eventually("several probes happen", || {
            world.spy.count(FakeOp::Probe) >= 3
        });
        pending.assert_blocked("acquire of an unready model");
        world.fs().set_readiness(Readiness::Ready);
        let lease = pending.finish("acquire").expect("ready model");
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.id_of(lease.model()), lease.container_id());
    });
}

#[test]
fn c9_running_container_without_endpoint_is_not_ready() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        let spec = spec("unpublished");
        world.plant(&spec, ContainerState::Running);
        world.fs().unpublish(&spec.model.container_name());
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Unhealthy { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 0);
        world.assert_unheld(&spec.model);
        assert!(world.container(&spec.model).is_none());
    });
}

#[test]
fn c9_adopted_container_replaced_during_the_probe_is_never_returned() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("swapped");
        let old = world.plant(&spec, ContainerState::Running);
        let labels = world.labels(&spec);
        let name = spec.model.container_name();
        *locked(&world.spy.probe_hook) = Some(Box::new(move |fs: &FsRuntime| {
            fs.delete(&name);
            fs.insert(&name, labels, ContainerState::Running);
        }));
        match leaser.acquire(&spec) {
            Ok(lease) => {
                assert_ne!(lease.container_id(), old);
                assert_eq!(lease.container_id(), world.id_of(&spec.model));
                let record = world.container(&spec.model).expect("container");
                assert_eq!(Some(lease.endpoint()), record.endpoint);
            }
            Err(_) => world.assert_unheld(&spec.model),
        }
        assert!(world.spy.count(FakeOp::Probe) >= 1);
    });
}

#[test]
fn c9_adopted_container_stopped_during_the_probe_is_never_returned() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("stopped-while-probed");
        let old = world.plant(&spec, ContainerState::Running);
        let name = spec.model.container_name();
        *locked(&world.spy.probe_hook) = Some(Box::new(move |fs: &FsRuntime| {
            fs.set_state(&name, ContainerState::Stopped);
        }));
        match leaser.acquire(&spec) {
            Ok(lease) => {
                assert_ne!(lease.container_id(), old);
                let record = world.container(&spec.model).expect("container");
                assert_eq!(record.id, lease.container_id());
                assert_eq!(record.state, ContainerState::Running);
            }
            Err(_) => world.assert_unheld(&spec.model),
        }
    });
}

fn foreign_labels(world: &World, spec: &ModelSpec) -> Vec<BTreeMap<String, String>> {
    let owned = world.labels(spec);
    let mut variants = vec![BTreeMap::new()];
    for label in [MANAGED_LABEL, DOMAIN_LABEL, MODEL_LABEL] {
        let mut missing = owned.clone();
        missing.remove(label);
        variants.push(missing);
        let mut altered = owned.clone();
        altered.insert(label.to_string(), "someone-else".to_string());
        variants.push(altered);
    }
    variants
}

#[test]
fn c10_acquire_refuses_a_foreign_container_and_leaves_it_alone() {
    scenario(|world| {
        let spec = spec("foreign");
        let name = spec.model.container_name();
        for labels in foreign_labels(&world, &spec) {
            for state in [ContainerState::Running, ContainerState::Stopped] {
                world.fs().delete(&name);
                world.fs().insert(&name, labels.clone(), state);
                let before = world.container(&spec.model);
                world.spy.forget();
                let (leaser, spawner) = world.live();
                let result = leaser.acquire(&spec);
                assert!(
                    matches!(&result, Err(LifecycleError::NotOwned { name: n }) if *n == name),
                    "{labels:?}: {result:?}"
                );
                assert!(spawner.spawned() <= 1);
                eventually("the watchdog exits", || {
                    is_free(&world.path(&spec.model, "watchdog"))
                });
                assert_eq!(world.container(&spec.model), before);
                assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
                world.assert_unheld(&spec.model);
            }
        }
    });
}

#[test]
fn c10_release_and_heartbeat_ignore_a_foreign_replacement() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("usurped");
        let name = spec.model.container_name();
        let lease = acquire(&leaser, &spec);
        world.fs().delete(&name);
        let foreign = world
            .fs()
            .insert(&name, BTreeMap::new(), ContainerState::Running);
        eventually("the lease notices", || lease.is_lost());
        assert_eq!(release(lease), Released::AlreadyAbsent);
        assert_eq!(world.id_of(&spec.model), foreign);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &foreign), 0);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &foreign), 0);
    });
}

#[test]
fn c10_watchdog_never_removes_or_heartbeats_a_foreign_container() {
    scenario(|world| {
        let spec = spec("bystander");
        let name = spec.model.container_name();
        let foreign = world
            .fs()
            .insert(&name, BTreeMap::new(), ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, config()));
        dog.running_until("the watchdog inspects repeatedly", || {
            world.spy.count(FakeOp::Inspect) >= 5
        });
        assert!(world.spy.mutations().is_empty());
        drop(holder);
        dog.assert_finished();
        assert_eq!(world.id_of(&spec.model), foreign);
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c11_owned_stopped_container_is_removed_and_replaced() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("stopped");
        let old = world.plant(&spec, ContainerState::Stopped);
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert!(world.spy.position(FakeOp::Remove) < world.spy.position(FakeOp::Run));
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c11_paused_or_unknown_state_fails_without_mutation() {
    scenario(|world| {
        let leaser = world.quiet();
        for (index, state) in [
            ContainerState::Paused,
            ContainerState::Unknown("weird".to_string()),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = spec(&format!("unusable-{index}"));
            world.plant(&spec, state.clone());
            let before = world.container(&spec.model);
            world.spy.forget();
            let result = leaser.acquire(&spec);
            assert!(
                matches!(
                    &result,
                    Err(LifecycleError::UnusableState { name, state: found })
                        if *name == spec.model.container_name() && *found == state
                ),
                "{result:?}"
            );
            assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
            assert_eq!(world.container(&spec.model), before);
            world.assert_unheld(&spec.model);
            world.assert_no_record(&spec.model);
        }
    });
}

#[test]
fn c11_name_in_use_leads_to_reinspection_and_adoption() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("raced");
        *locked(&world.spy.run_fault) = Some(RunFault::LoseRaceToOwned);
        let lease = acquire(&leaser, &spec);
        assert_eq!(lease.container_id(), world.id_of(&spec.model));
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
    });
}

#[test]
fn c11_name_in_use_by_a_foreign_container_fails_not_owned() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("raced-foreign");
        *locked(&world.spy.run_fault) = Some(RunFault::LoseRaceToForeign);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::NotOwned { .. })),
            "{result:?}"
        );
        assert!(world.container(&spec.model).is_some());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c11_persistent_name_in_use_fails_at_the_deadline() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let config = virtual_config();
        let leaser = world.leaser_with(
            config.clone(),
            world.idle_spawner(),
            world.stoppable(timer.clone()),
        );
        let spec = spec("squatted");
        *locked(&world.spy.run_fault) = Some(RunFault::NameAlwaysInUse);
        let result = leaser.acquire(&spec);
        assert!(result.is_err(), "{result:?}");
        assert!(timer.elapsed() >= config.startup_timeout);
        assert!(world.spy.count(FakeOp::Run) >= 2);
        assert!(world.spy.count(FakeOp::Inspect) >= 2);
        world.assert_unheld(&spec.model);
    });
}

fn exits_during_startup(world: Arc<World>, vanish: bool) {
    let leaser = world.quiet();
    let spec = spec("short-lived");
    let model = spec.model.clone();
    let name = model.container_name();
    world.fs().pause(FakeOp::Probe);
    let pending = Pending::start(move || leaser.acquire(&spec));
    eventually("the acquire reaches its probe", || {
        !world.fs().waiting(FakeOp::Probe).is_empty()
    });
    if vanish {
        world.fs().delete(&name);
    } else {
        world.fs().set_state(&name, ContainerState::Stopped);
    }
    world.fs().resume(FakeOp::Probe);
    let result = pending.finish("acquire");
    assert!(
        matches!(&result, Err(LifecycleError::Exited { name: n }) if *n == name),
        "{result:?}"
    );
    assert_eq!(world.spy.count(FakeOp::Run), 1);
    assert!(world.container(&model).is_none());
    world.assert_unheld(&model);
}

#[test]
fn c11_created_container_found_stopped_fails_exited_without_a_second_run() {
    scenario(|world| exits_during_startup(world, false));
}

#[test]
fn c11_created_container_found_gone_fails_exited_without_a_second_run() {
    scenario(|world| exits_during_startup(world, true));
}

#[test]
fn c11_created_container_replaced_by_another_id_does_not_run_again() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("replaced");
        let labels = world.labels(&spec);
        let name = spec.model.container_name();
        *locked(&world.spy.probe_hook) = Some(Box::new(move |fs: &FsRuntime| {
            fs.delete(&name);
            fs.insert(&name, labels, ContainerState::Running);
        }));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Exited { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c11_created_container_lost_right_after_run_fails_exited_without_a_second_run() {
    scenario(|world| {
        let leaser = world.quiet();
        for (index, fault) in [RunFault::VanishAfterRun, RunFault::StopAfterRun]
            .into_iter()
            .enumerate()
        {
            let spec = spec(&format!("stillborn-{index}"));
            *locked(&world.spy.run_fault) = Some(fault);
            world.spy.forget();
            let result = leaser.acquire(&spec);
            assert!(
                matches!(
                    &result,
                    Err(LifecycleError::Exited { name })
                        if *name == spec.model.container_name()
                ),
                "{fault:?}: {result:?}"
            );
            assert_eq!(world.spy.count(FakeOp::Run), 1, "{fault:?}");
            assert!(world.container(&spec.model).is_none());
            world.assert_unheld(&spec.model);
            world.assert_no_record(&spec.model);
        }
    });
}

fn spec_variants(base: &ModelSpec) -> Vec<(&'static str, ModelSpec, LifecycleConfig)> {
    let mut variants = Vec::new();
    let mut change = |what, edit: &dyn Fn(&mut ModelSpec, &mut LifecycleConfig)| {
        let mut spec = base.clone();
        let mut config = config();
        edit(&mut spec, &mut config);
        variants.push((what, spec, config));
    };
    change("image", &|spec, _| spec.image.push('2'));
    change("command", &|spec, _| spec.command.push("-v".to_string()));
    change("port", &|spec, _| spec.port = 8081);
    change("env", &|spec, _| {
        spec.env.insert("A".to_string(), "1".to_string());
    });
    change("volumes", &|spec, _| {
        spec.volumes.push(volume("weights", "/models"))
    });
    change("devices", &|spec, _| {
        spec.devices.push("/dev/null".to_string())
    });
    change("ttl", &|_, config| {
        config.heartbeat_ttl = Duration::from_secs(601)
    });
    change("grace", &|_, config| {
        config.stop_grace = Duration::from_secs(2)
    });
    variants
}

#[test]
fn c12_spec_change_with_other_holders_conflicts_and_keeps_the_container() {
    scenario(|world| {
        let base = spec("conflict");
        let holder = acquire(&world.quiet(), &base);
        for (what, spec, config) in spec_variants(&base) {
            let result = world.quiet_with(config).acquire(&spec);
            assert!(
                matches!(
                    &result,
                    Err(LifecycleError::SpecConflict { name })
                        if *name == base.model.container_name()
                ),
                "{what}: {result:?}"
            );
            assert_eq!(world.id_of(&base.model), holder.container_id(), "{what}");
            world.assert_held(&base.model);
        }
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(release(holder), Released::Stopped);
    });
}

#[test]
fn c12_stopped_container_with_another_spec_conflicts_while_held() {
    scenario(|world| {
        let base = spec("stopped-conflict");
        let holder = acquire(&world.quiet(), &base);
        let name = base.model.container_name();
        world.fs().set_state(&name, ContainerState::Stopped);
        let mut changed = base.clone();
        changed.image.push('2');
        let result = world.quiet().acquire(&changed);
        assert!(
            matches!(result, Err(LifecycleError::SpecConflict { .. })),
            "{result:?}"
        );
        assert_eq!(world.id_of(&base.model), holder.container_id());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_held(&base.model);
    });
}

#[test]
fn c12_owned_container_without_a_spec_label_is_replaced_when_unheld() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("unlabelled-spec");
        let mut labels = world.labels(&spec);
        labels.remove(SPEC_LABEL);
        let old = world.fs().insert(
            &spec.model.container_name(),
            labels,
            ContainerState::Running,
        );
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c12_spec_change_without_holders_replaces_the_container() {
    scenario(|world| {
        let base = spec("upgrade");
        let leaser = world.quiet();
        let first = acquire(&leaser, &base);
        let old = first.container_id().to_string();
        discard(first);
        let mut changed = base.clone();
        changed.image.push('2');
        let second = acquire(&leaser, &changed);
        assert_ne!(second.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        let labels = world.container(&base.model).expect("container").labels;
        assert_eq!(
            labels.get(SPEC_LABEL),
            world.labels(&changed).get(SPEC_LABEL)
        );
    });
}

#[test]
fn c12_reordered_volumes_and_devices_share_the_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let mut forward = spec("ordering");
        forward.volumes = vec![volume("one", "/one"), volume("two", "/two")];
        forward.devices = vec!["/dev/null".to_string(), "/dev/zero".to_string()];
        let mut backward = forward.clone();
        backward.volumes.reverse();
        backward.devices.reverse();
        let a = acquire(&leaser, &forward);
        let b = acquire(&leaser, &backward);
        assert_eq!(a.container_id(), b.container_id());
    });
}

#[test]
fn c13_model_missing_fails_at_once() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("absent-weights");
        world.fs().set_readiness(Readiness::ModelMissing);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                &result,
                Err(LifecycleError::ModelMissing { model }) if model == spec.model.as_str()
            ),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Probe), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
        world.assert_no_record(&spec.model);
        assert_heartbeats_stopped(&world);
    });
}

#[test]
fn c13_not_ready_retries_until_startup_timeout_then_unhealthy() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let config = virtual_config();
        let leaser = world.leaser_with(
            config.clone(),
            world.idle_spawner(),
            world.stoppable(timer.clone()),
        );
        let spec = spec("never-ready");
        world
            .fs()
            .set_readiness(Readiness::NotReady("loading".to_string()));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                &result,
                Err(LifecycleError::Unhealthy { name, .. })
                    if *name == spec.model.container_name()
            ),
            "{result:?}"
        );
        assert!(timer.elapsed() >= config.startup_timeout);
        assert!(world.spy.count(FakeOp::Probe) >= 2);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
        assert_heartbeats_stopped(&world);
    });
}

#[test]
fn c13_run_that_times_out_after_creating_removes_the_unheld_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("late-run");
        *locked(&world.spy.run_fault) = Some(RunFault::TimedOutAfterCreate);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                result,
                Err(LifecycleError::Runtime(RuntimeError::TimedOut(_)))
            ),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.spy.count(FakeOp::Remove), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c13_run_errors_fail_the_acquire_and_leave_no_lease() {
    scenario(|world| {
        let leaser = world.quiet();
        for (index, fault) in [Some(RunFault::ImageMissing), Some(RunFault::TimedOut), None]
            .into_iter()
            .enumerate()
        {
            let spec = spec(&format!("run-error-{index}"));
            *locked(&world.spy.run_fault) = fault;
            if fault.is_none() {
                world.fs().fail_next(FakeOp::Run, 1);
            }
            world.spy.forget();
            let result = leaser.acquire(&spec);
            let expected = matches!(
                (fault, &result),
                (
                    Some(RunFault::ImageMissing),
                    Err(LifecycleError::Runtime(RuntimeError::ImageMissing(_))),
                ) | (
                    Some(RunFault::TimedOut),
                    Err(LifecycleError::Runtime(RuntimeError::TimedOut(_))),
                ) | (
                    None,
                    Err(LifecycleError::Runtime(RuntimeError::Failed { .. })),
                )
            );
            assert!(expected, "{fault:?}: {result:?}");
            assert_eq!(world.spy.count(FakeOp::Run), 1);
            world.assert_unheld(&spec.model);
            assert!(world.container(&spec.model).is_none());
            *locked(&world.spy.run_fault) = None;
            release(acquire(&leaser, &spec));
        }
    });
}

#[test]
fn c13_persistent_runtime_failures_leave_no_lease() {
    scenario(|world| {
        for (index, op) in [FakeOp::StoreIdentity, FakeOp::Inspect, FakeOp::Remove]
            .into_iter()
            .enumerate()
        {
            let timer = Arc::new(ManualTimer::default());
            let leaser = world.leaser_with(
                virtual_config(),
                world.idle_spawner(),
                world.stoppable(timer),
            );
            let spec = spec(&format!("broken-{index}"));
            world.plant(&spec, ContainerState::Stopped);
            world.spy.forget();
            world.fs().fail_next(op, FOREVER);
            let result = leaser.acquire(&spec);
            assert!(result.is_err(), "{op:?}: {result:?}");
            world.fs().fail_next(op, 0);
            world.assert_unheld(&spec.model);
            assert_eq!(world.spy.count(FakeOp::Run), 0, "{op:?}");
            if op == FakeOp::StoreIdentity {
                assert!(world.spy.mutations().is_empty());
                assert!(world.container(&spec.model).is_some());
            }
        }
    });
}

#[test]
fn c13_failure_with_another_holder_keeps_the_container() {
    scenario(|world| {
        let spec = spec("shared-failure");
        let holder = acquire(&world.quiet(), &spec);
        let timer = Arc::new(ManualTimer::default());
        let second = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        world
            .fs()
            .set_readiness(Readiness::NotReady("busy".to_string()));
        let unhealthy = second.acquire(&spec);
        assert!(
            matches!(unhealthy, Err(LifecycleError::Unhealthy { .. })),
            "{unhealthy:?}"
        );
        world.fs().set_readiness(Readiness::ModelMissing);
        let missing = second.acquire(&spec);
        assert!(
            matches!(missing, Err(LifecycleError::ModelMissing { .. })),
            "{missing:?}"
        );
        assert_eq!(world.id_of(&spec.model), holder.container_id());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_held(&spec.model);
        assert_eq!(release(holder), Released::Stopped);
    });
}

#[test]
fn c13_failure_without_holders_removes_an_adopted_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("adopted-failure");
        let old = world.plant(&spec, ContainerState::Running);
        world.fs().set_readiness(Readiness::ModelMissing);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::ModelMissing { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c13_one_failed_inspection_is_retried() {
    scenario(|world| {
        let leaser = world.quiet();
        let adopted = spec("flaky-adoption");
        let old = world.plant(&adopted, ContainerState::Running);
        world.fs().fail_next(FakeOp::Inspect, 1);
        let lease = acquire(&leaser, &adopted);
        assert_eq!(lease.container_id(), old);
        release(lease);

        let confirmed = spec("flaky-confirmation");
        *locked(&world.spy.probe_hook) = Some(Box::new(|fs: &FsRuntime| {
            fs.fail_next(FakeOp::Inspect, 1);
        }));
        release(acquire(&leaser, &confirmed));
    });
}

#[test]
fn c13_inspection_failures_end_at_the_startup_timeout() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        let spec = spec("blind-adoption");
        world.plant(&spec, ContainerState::Running);
        world.spy.forget();
        world.fs().fail_next(FakeOp::Inspect, FOREVER);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Unhealthy { .. })),
            "{result:?}"
        );
        assert!(world.spy.count(FakeOp::Inspect) > 3);
        assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
        world.assert_unheld(&spec.model);
    });
}

fn during_the_first_heartbeat(
    world: &World,
    damage: impl FnOnce(&FsRuntime, &str),
) -> Result<ModelLease, LifecycleError> {
    let leaser = world.quiet();
    let spec = spec("raced");
    let name = spec.model.container_name();
    world.fs().pause(FakeOp::Heartbeat);
    let pending = Pending::start(move || leaser.acquire(&spec));
    eventually("the first heartbeat is in flight", || {
        !world.fs().waiting(FakeOp::Heartbeat).is_empty()
    });
    damage(world.fs(), &name);
    world.fs().resume(FakeOp::Heartbeat);
    pending.finish("acquire")
}

#[test]
fn c11_created_container_stopped_before_its_first_heartbeat_fails_exited() {
    scenario(|world| {
        let result = during_the_first_heartbeat(&world, |fs, name| {
            fs.set_state(name, ContainerState::Stopped);
        });
        assert!(
            matches!(result, Err(LifecycleError::Exited { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.container(&key("raced")), None);
        world.assert_unheld(&key("raced"));
    });
}

#[test]
fn c11_created_container_that_answers_expired_is_removed_without_a_second_run() {
    scenario(|world| {
        let result = during_the_first_heartbeat(&world, |fs, name| fs.expire(name));
        assert!(
            matches!(result, Err(LifecycleError::Exited { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.container(&key("raced")), None);
        world.assert_no_record(&key("raced"));
    });
}

#[test]
fn c9_a_lease_whose_heartbeat_is_lost_during_the_probe_is_never_returned() {
    scenario(|world| {
        let leaser = world.quiet_with(LifecycleConfig {
            startup_timeout: Duration::from_secs(2),
            ..config()
        });
        let spec = spec("lost-in-probe");
        let spy = Arc::clone(&world.spy);
        *locked(&world.spy.probe_hook) = Some(Box::new(move |_: &FsRuntime| {
            spy.beats_gone.store(true, Ordering::SeqCst);
            eventually("a periodic heartbeat is refused", || {
                spy.sabotaged.load(Ordering::SeqCst) > 0
            });
            thread::sleep(Duration::from_secs(2));
        }));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Unhealthy { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Probe), 1);
        world.assert_unheld(&spec.model);
    });
}
