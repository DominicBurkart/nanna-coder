#![cfg(unix)]

#[path = "model_lifecycle_support/protocol.rs"]
mod protocol;
#[path = "model_lifecycle_support/protocol_contended.rs"]
mod protocol_contended;
#[path = "model_lifecycle_support/protocol_recovery.rs"]
mod protocol_recovery;
#[path = "model_lifecycle_support/protocol_virtual_time.rs"]
mod protocol_virtual_time;

use harness::model_lifecycle::fake::FakeOp;
use harness::model_lifecycle::{
    ContainerState, LifecycleConfig, LifecycleError, ModelSpec, Readiness, Released, Timer,
};
use protocol::*;
use protocol_contended::*;
use protocol_recovery::*;
use protocol_virtual_time::*;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

const FD_SCAN_LIMIT: libc::c_int = 4096;

impl World {
    fn fork_holder(&self, inherited: &Path) -> libc::pid_t {
        let keep = descriptors_on(inherited);
        assert!(!keep.is_empty(), "no descriptor is open on {inherited:?}");
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            for fd in 3..FD_SCAN_LIMIT {
                if !keep.contains(&fd) {
                    unsafe {
                        libc::close(fd);
                    }
                }
            }
            unsafe {
                libc::alarm(120);
                libc::pause();
                libc::_exit(0);
            }
        }
        assert!(pid > 0, "fork failed");
        locked(&self.forks).push(pid);
        pid
    }
}

fn descriptors_on(path: &Path) -> Vec<libc::c_int> {
    let target = fs::canonicalize(path).expect("open path");
    fs::read_dir("/proc/self/fd")
        .expect("descriptor table")
        .filter_map(Result::ok)
        .filter(|entry| fs::read_link(entry.path()).is_ok_and(|link| link == target))
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

#[test]
fn c19_undelivered_lease_of_a_dropped_spawn_blocking_handle_is_freed() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let leaser = Arc::new(leaser);
        let spec = spec("abandoned");
        let model = spec.model.clone();
        world.fs().pause(FakeOp::Probe);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let handle = tokio::task::spawn_blocking(move || leaser.acquire(&spec));
            eventually("the acquire reaches its probe", || {
                !world.fs().waiting(FakeOp::Probe).is_empty()
            });
            drop(handle);
            world.fs().resume(FakeOp::Probe);
        });
        drop(runtime);
        eventually("the abandoned container is removed", || {
            world.container(&model).is_none()
        });
        world.assert_unheld(&model);
    });
}

#[test]
fn c14_acquire_times_out_on_a_busy_ctl_without_mutation() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let spawner = Arc::new(NoopSpawner::default());
        let config = virtual_config();
        let leaser = world.leaser_with(
            config.clone(),
            spawner.clone(),
            world.stoppable(timer.clone()),
        );
        let spec = spec("busy-acquire");
        world.plant(&spec, ContainerState::Stopped);
        let ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                &result,
                Err(LifecycleError::LockTimeout { path })
                    if path.file_name() == world.path(&spec.model, "ctl").file_name()
            ),
            "{result:?}"
        );
        assert!(timer.elapsed() >= config.lock_timeout);
        assert!(world.spy.mutations().is_empty());
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 0);
        world.assert_unheld(&spec.model);
        drop(ctl);
    });
}

#[test]
fn c14_release_times_out_but_has_given_up_its_lease() {
    scenario(|world| {
        let leaser = world.quiet_with(LifecycleConfig {
            lock_timeout: Duration::from_secs(2),
            ..config()
        });
        let spec = spec("busy-release");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        let ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        let result = lease.release();
        assert!(
            matches!(result, Err(LifecycleError::LockTimeout { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_unheld(&spec.model);
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
        drop(ctl);
        assert_eq!(acquire(&leaser, &spec).container_id(), id);
    });
}

#[test]
fn c14_acquire_and_release_proceed_once_ctl_is_freed() {
    scenario(|world| {
        let leaser = Arc::new(world.quiet());
        let spec = spec("patient");
        let model = spec.model.clone();
        let ctl = Held::exclusive(&world.path(&model, "ctl"));
        let worker = Arc::clone(&leaser);
        let pending = Pending::start(move || worker.acquire(&spec));
        pending.assert_blocked("acquire under a busy ctl");
        assert!(world.spy.mutations().is_empty());
        drop(ctl);
        let lease = pending.finish("acquire").expect("acquire");
        let ctl = Held::exclusive(&world.path(&model, "ctl"));
        let pending = Pending::start(move || lease.release());
        pending.assert_blocked("release under a busy ctl");
        eventually("the lease is given up", || {
            is_free(&world.path(&model, "lease"))
        });
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        drop(ctl);
        assert_eq!(
            pending.finish("release").expect("release"),
            Released::Stopped
        );
    });
}

fn assert_mismatch<T: std::fmt::Debug>(
    result: Result<T, LifecycleError>,
    expected_recorded: &str,
    expected_found: &str,
) {
    assert!(
        matches!(
            &result,
            Err(LifecycleError::StoreMismatch { recorded, found })
                if recorded == expected_recorded && found == expected_found
        ),
        "{result:?}"
    );
}

#[test]
fn c15_first_writer_records_the_store() {
    scenario(|world| {
        let leaser = world.quiet();
        let store = world.locks.join("store");
        assert!(!store.exists());
        release(acquire(&leaser, &spec("first-writer")));
        let recorded = fs::read_to_string(&store).expect("store file");
        assert!(recorded.contains("fake-store"), "{recorded:?}");
    });
}

#[test]
fn c15_acquire_with_another_store_fails_before_mutation() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        release(acquire(&leaser, &spec("seed")));
        let recorded = fs::read(world.locks.join("store")).expect("store file");
        world.fs().set_store_identity("store-b");
        let spec = spec("other-store");
        world.plant(&spec, ContainerState::Stopped);
        world.spy.forget();
        assert_mismatch(leaser.acquire(&spec), "store-a", "store-b");
        assert!(world.spy.mutations().is_empty());
        assert!(world.container(&spec.model).is_some());
        world.assert_unheld(&spec.model);
        assert_eq!(
            fs::read(world.locks.join("store")).expect("store file"),
            recorded
        );
    });
}

#[test]
fn c15_release_with_another_store_removes_nothing() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        let spec = spec("release-store");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.fs().set_store_identity("store-b");
        assert_mismatch(lease.release(), "store-a", "store-b");
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_unheld(&spec.model);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c15_sweep_with_another_store_removes_nothing() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        let spec = spec("sweep-store");
        discard(acquire(&leaser, &spec));
        world.fs().set_store_identity("store-b");
        world.spy.forget();
        assert_mismatch(leaser.sweep(), "store-a", "store-b");
        assert!(world.spy.mutations().is_empty());
        assert!(world.container(&spec.model).is_some());
    });
}

#[test]
fn c15_pending_record_is_left_alone_under_another_store() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        let spec = spec("pending-store");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.fs().set_store_identity("store-b");
        world.spy.forget();
        assert_mismatch(leaser.acquire(&spec), "store-a", "store-b");
        assert_mismatch(leaser.sweep(), "store-a", "store-b");
        assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
        world.assert_record(&spec.model, &old);
        assert_eq!(world.id_of(&spec.model), old);
    });
}

#[test]
fn c15_concurrent_first_writers_agree_on_one_store() {
    scenario(|world| {
        let first = Spy::open(&world.root.join("fake-a"));
        let second = Spy::open(&world.root.join("fake-b"));
        first.fs.set_store_identity("store-a");
        second.fs.set_store_identity("store-b");
        for round in 0..6 {
            let _ = fs::remove_file(world.locks.join("store"));
            let leasers = [&first, &second].map(|spy| {
                world.leaser_over(
                    Arc::clone(spy),
                    config(),
                    world.idle_spawner(),
                    world.real_timer(),
                )
            });
            let barrier = Barrier::new(6);
            let winners: BTreeSet<usize> = thread::scope(|scope| {
                let workers: Vec<_> = (0..6)
                    .map(|worker| {
                        let (leasers, barrier) = (&leasers, &barrier);
                        scope.spawn(move || {
                            let spec = spec(&format!("race-{round}-{worker}"));
                            barrier.wait();
                            match leasers[worker % 2].acquire(&spec) {
                                Ok(lease) => {
                                    discard(lease);
                                    Some(worker % 2)
                                }
                                Err(LifecycleError::StoreMismatch { .. }) => None,
                                Err(error) => panic!("unexpected error: {error}"),
                            }
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .filter_map(|worker| worker.join().expect("worker"))
                    .collect()
            });
            assert_eq!(winners.len(), 1, "round {round}: {winners:?}");
        }
    });
}

#[test]
fn c16_ctl_is_free_after_acquire_release_and_failure() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("ctl-free");
        let ctl = world.path(&spec.model, "ctl");
        let a = acquire(&leaser, &spec);
        assert!(ctl.exists());
        assert!(is_free(&ctl));
        let b = acquire(&leaser, &spec);
        assert!(is_free(&ctl));
        release(a);
        assert!(is_free(&ctl));
        release(b);
        assert!(is_free(&ctl));
        world.fs().set_readiness(Readiness::ModelMissing);
        assert!(leaser.acquire(&spec).is_err());
        assert!(is_free(&ctl));
    });
}

#[test]
fn c16_each_lease_keeps_its_own_lock() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("independent");
        let a = acquire(&leaser, &spec);
        world.assert_held(&spec.model);
        let b = acquire(&leaser, &spec);
        let c = acquire(&leaser, &spec);
        let open = descriptors_on(&world.path(&spec.model, "lease"));
        assert!(open.len() >= 3, "leases share descriptors: {open:?}");
        release(a);
        world.assert_held(&spec.model);
        discard(c);
        world.assert_held(&spec.model);
        world.fs().set_readiness(Readiness::ModelMissing);
        assert!(leaser.acquire(&spec).is_err());
        world.assert_held(&spec.model);
        let shared = Held::shared(&world.path(&spec.model, "lease"));
        drop(shared);
        world.assert_held(&spec.model);
        discard(b);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c16_lock_files_persist_and_keep_their_inode() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("persistent");
        let paths = ["ctl", "lease", "watchdog"].map(|ext| world.path(&spec.model, ext));
        release(acquire(&leaser, &spec));
        let inodes = paths
            .clone()
            .map(|path| fs::metadata(path).expect("lock file").ino());
        eventually("the watchdog exits", || is_free(&paths[2]));
        release(acquire(&leaser, &spec));
        discard(acquire(&leaser, &spec));
        eventually("the watchdog removes the container", || {
            world.container(&spec.model).is_none() && is_free(&paths[2])
        });
        for (path, inode) in paths.iter().zip(inodes) {
            assert_eq!(fs::metadata(path).expect("lock file").ino(), inode);
        }
    });
}

#[test]
fn c16_a_lock_on_a_replaced_file_is_not_trusted() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("replaced-ctl");
        let ctl = world.path(&spec.model, "ctl");
        let old = Held::exclusive(&ctl);
        let pending = Pending::start(move || leaser.acquire(&spec));
        pending.assert_blocked("acquire under the old ctl");
        let staged = world.locks.join("staged-ctl");
        let new = Held::exclusive(&staged);
        fs::rename(&staged, &ctl).expect("replace ctl");
        drop(old);
        pending.assert_blocked("acquire under the replacement ctl");
        assert!(world.spy.mutations().is_empty());
        drop(new);
        pending.finish("acquire").expect("acquire");
    });
}

#[test]
fn c16_a_wait_for_the_lease_lock_has_a_deadline() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let spawner = Arc::new(NoopSpawner::default());
        let leaser = world.leaser_with(virtual_config(), spawner.clone(), world.stoppable(timer));
        let spec = spec("blocked-lease");
        world.plant(&spec, ContainerState::Stopped);
        let blocker = Held::exclusive(&world.path(&spec.model, "lease"));
        let result = leaser.acquire(&spec);
        assert!(result.is_err(), "{result:?}");
        assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 0);
        assert!(is_free(&world.path(&spec.model, "ctl")));
        drop(blocker);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c16_a_transaction_never_takes_another_models_ctl() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let other = key("unrelated");
        let _ctl = Held::exclusive(&world.path(&other, "ctl"));
        let spec = spec("independent-ctl");
        Pending::start(move || {
            release(acquire(&leaser, &spec));
        })
        .finish("acquire and release beside a busy model");
    });
}

#[test]
fn c17_forked_child_does_not_keep_a_released_or_dropped_lease() {
    scenario(|world| {
        let leaser = world.quiet();
        for (name, dropped) in [("forked-release", false), ("forked-drop", true)] {
            let spec = spec(name);
            let lease = acquire(&leaser, &spec);
            let pid = world.fork_holder(&world.path(&spec.model, "lease"));
            if dropped {
                discard(lease);
                world.assert_unheld(&spec.model);
            } else {
                assert_eq!(release(lease), Released::Stopped);
                world.assert_unheld(&spec.model);
            }
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "child is still alive");
            locked(&world.forks).retain(|other| *other != pid);
            reap(pid);
        }
    });
}

#[test]
fn c17_spawned_program_does_not_keep_a_released_lease() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("spawned-child");
        let lease = acquire(&leaser, &spec);
        let child = Command::new("sleep")
            .arg("120")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        locked(&world.children).push(child);
        assert_eq!(release(lease), Released::Stopped);
        world.assert_unheld(&spec.model);
        let alive = locked(&world.children)
            .iter_mut()
            .all(|child| child.try_wait().expect("child state").is_none());
        assert!(alive);
    });
}

#[test]
fn c18_release_reports_still_held_then_stopped() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("outcomes");
        let a = acquire(&leaser, &spec);
        let b = acquire(&leaser, &spec);
        let id = a.container_id().to_string();
        assert_eq!(release(a), Released::StillHeld);
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        assert_eq!(release(b), Released::Stopped);
        assert!(world.container(&spec.model).is_none());
        assert_eq!(world.spy.count_for(FakeOp::Remove, &id), 1);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c18_release_without_an_owned_container_reports_already_absent() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("vanished");
        let lease = acquire(&leaser, &spec);
        world.fs().delete(&spec.model.container_name());
        assert_eq!(release(lease), Released::AlreadyAbsent);
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
    });
}

#[test]
fn c18_release_removes_whatever_owned_container_remains() {
    scenario(|world| {
        let leaser = world.quiet();
        let replaced = spec("replaced-owned");
        let lease = acquire(&leaser, &replaced);
        world.fs().delete(&replaced.model.container_name());
        let newer = world.plant(&replaced, ContainerState::Running);
        assert_eq!(release(lease), Released::Stopped);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &newer), 1);
        assert!(world.container(&replaced.model).is_none());
        let stopped = spec("stopped-owned");
        let lease = acquire(&leaser, &stopped);
        world
            .fs()
            .set_state(&stopped.model.container_name(), ContainerState::Stopped);
        assert_eq!(release(lease), Released::Stopped);
        assert!(world.container(&stopped.model).is_none());
    });
}

#[test]
fn c18_failed_removal_returns_the_error_and_keeps_the_record() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("stuck");
        let id = leave_pending_record(&world, &leaser, &spec);
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c19_drop_makes_no_runtime_call_and_frees_the_lock() {
    scenario(|world| {
        let leaser = world.quiet_with(silent_config());
        let spec = spec("silent-drop");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        thread::sleep(STAYS_BLOCKED);
        world.spy.forget();
        discard(lease);
        world.assert_unheld(&spec.model);
        thread::sleep(STAYS_BLOCKED);
        assert!(world.spy.calls().is_empty(), "{:?}", world.spy.calls());
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c19_dropped_lease_stops_heartbeating() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("quiet-after-drop");
        let lease = acquire(&leaser, &spec);
        eventually("beats flow", || world.spy.count(FakeOp::Heartbeat) >= 3);
        discard(lease);
        thread::sleep(STAYS_BLOCKED);
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED * 2);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
    });
}

#[test]
fn c19_drop_does_not_wait_for_ctl_or_the_runtime() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("unblockable-drop");
        let lease = acquire(&leaser, &spec);
        let _ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        for op in ALL_OPS {
            world.fs().pause(op);
        }
        eventually("a heartbeat is in flight", || {
            !world.fs().waiting(FakeOp::Heartbeat).is_empty()
        });
        Pending::start(move || discard(lease)).finish("drop");
        world.assert_unheld(&spec.model);
        assert_eq!(world.fs().waiting(FakeOp::Heartbeat).len(), 1);
        for op in ALL_OPS {
            world.fs().resume(op);
        }
    });
}

#[test]
fn c19_watchdog_removes_the_container_after_the_last_drop() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("dropped");
        let a = acquire(&leaser, &spec);
        let b = acquire(&leaser, &spec);
        let id = a.container_id().to_string();
        discard(a);
        thread::sleep(STAYS_BLOCKED);
        assert_eq!(world.id_of(&spec.model), id);
        discard(b);
        eventually("the container is removed", || {
            world.container(&spec.model).is_none()
        });
        eventually("the watchdog exits", || {
            is_free(&world.path(&spec.model, "watchdog"))
        });
        world.assert_no_record(&spec.model);
        assert_events_alternate(&world.fs().events());
    });
}

#[test]
fn c20_record_exists_during_removal_and_is_deleted_after_confirmation() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("recorded");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.assert_no_record(&spec.model);
        world.spy.forget();
        world.fs().pause(FakeOp::Remove);
        let pending = Pending::start(move || lease.release());
        eventually("the removal starts", || {
            !world.fs().waiting(FakeOp::Remove).is_empty()
        });
        world.assert_record(&spec.model, &id);
        world.fs().resume(FakeOp::Remove);
        assert_eq!(
            pending.finish("release").expect("release"),
            Released::Stopped
        );
        world.assert_no_record(&spec.model);
        let calls = world.spy.calls();
        let removal = calls
            .iter()
            .position(|call| call.op == FakeOp::Remove)
            .expect("removal");
        assert_eq!(calls[removal].arg, id);
        assert!(
            calls[removal..]
                .iter()
                .any(|call| matches!(call.op, FakeOp::Inspect | FakeOp::List)),
            "removal was not confirmed"
        );
    });
}

#[test]
fn c20_unconfirmed_removal_keeps_the_record() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("unconfirmed");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.spy.blind_after_remove.store(true, Ordering::SeqCst);
        let result = lease.release();
        assert!(result.is_err(), "{result:?}");
        world.assert_record(&spec.model, &id);
        world.spy.blind_after_remove.store(false, Ordering::SeqCst);
        world.fs().fail_next(FakeOp::Inspect, 0);
        world.fs().fail_next(FakeOp::List, 0);
        let next = acquire(&leaser, &spec);
        assert_ne!(next.container_id(), id);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_removal_that_left_the_container_is_not_reported_as_stopped() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("lying-remove");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        let result = lease.release();
        assert!(!matches!(result, Ok(Released::Stopped)), "{result:?}");
        assert!(!matches!(result, Ok(Released::AlreadyAbsent)), "{result:?}");
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

#[test]
fn c20_acquire_completes_a_pending_record_and_never_adopts_it() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("pending");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.spy.forget();
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert!(world.spy.position(FakeOp::Remove) < world.spy.position(FakeOp::Run));
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_acquire_fails_while_a_recorded_removal_cannot_complete() {
    scenario(|world| {
        let spec = spec("unremovable");
        let old = leave_pending_record(&world, &world.quiet(), &spec);
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        world.spy.forget();
        world.fs().fail_next(FakeOp::Remove, FOREVER);
        let result = leaser.acquire(&spec);
        assert!(result.is_err(), "{result:?}");
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 0);
        world.assert_record(&spec.model, &old);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c20_record_of_an_already_gone_container_is_cleared() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("already-gone");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.fs().delete(&spec.model.container_name());
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_sweep_completes_a_pending_record() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("swept-record");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.spy.forget();
        leaser.sweep().expect("sweep");
        assert!(world.spy.count_for(FakeOp::Remove, &old) >= 1);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_watchdog_completes_a_pending_record_before_touching_the_container() {
    scenario(|world| {
        let spec = spec("watched-record");
        let old = leave_pending_record(&world, &world.quiet(), &spec);
        for file in locked(&world.idle).drain(..) {
            fs4::FileExt::unlock(&file).expect("release idle watchdog");
        }
        world.spy.forget();
        world
            .watch(world.request(&spec.model, config()))
            .assert_finished();
        assert!(world.spy.count_for(FakeOp::Remove, &old) >= 1);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_release_completes_a_pending_record_while_others_hold() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("release-record");
        let first = acquire(&leaser, &spec);
        let second = acquire(&leaser, &spec);
        let old = first.container_id().to_string();
        world.fs().expire(&spec.model.container_name());
        world.fs().fail_next(FakeOp::Remove, 1);
        let failed = leaser.acquire(&spec);
        assert!(failed.is_err(), "{failed:?}");
        world.assert_record(&spec.model, &old);
        assert_eq!(world.id_of(&spec.model), old);
        world.spy.forget();
        assert_eq!(release(first), Released::StillHeld);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
        world.assert_held(&spec.model);
        discard(second);
    });
}

#[test]
fn c20_acquire_never_runs_past_or_adopts_an_unconfirmed_removal() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        let spec = spec("lying-replace");
        let old = world.plant(&spec, ContainerState::Stopped);
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        let first = leaser.acquire(&spec);
        assert!(first.is_err(), "{first:?}");
        world.assert_record(&spec.model, &old);
        world
            .fs()
            .set_state(&spec.model.container_name(), ContainerState::Running);
        world.spy.forget();
        let second = leaser.acquire(&spec);
        assert!(second.is_err(), "{second:?}");
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert_eq!(world.spy.count(FakeOp::Probe), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 0);
        world.assert_record(&spec.model, &old);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c20_sweep_does_not_claim_an_unconfirmed_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("lying-sweep");
        discard(acquire(&leaser, &spec));
        let id = world.id_of(&spec.model);
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        if let Ok(names) = leaser.sweep() {
            assert!(names.is_empty(), "{names:?}");
        }
        assert!(world.spy.count_for(FakeOp::Remove, &id) >= 1);
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

#[test]
fn c20_a_failed_remove_of_a_container_that_is_gone_completes_the_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        for (name, expired) in [("raced-stopped", false), ("raced-expired", true)] {
            let spec = spec(name);
            let state = if expired {
                ContainerState::Running
            } else {
                ContainerState::Stopped
            };
            let old = world.plant(&spec, state);
            if expired {
                world.fs().expire(&spec.model.container_name());
            }
            world.spy.fail_after_removing.store(true, Ordering::SeqCst);
            let lease = acquire(&leaser, &spec);
            assert_ne!(lease.container_id(), old);
            world.assert_no_record(&spec.model);
            assert_eq!(release(lease), Released::Stopped);
            world.assert_no_record(&spec.model);
            assert!(world.container(&spec.model).is_none());
        }
    });
}

#[test]
fn c20_a_failed_inspection_never_hides_a_pending_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("blind-record");
        let first = acquire(&leaser, &spec);
        let old = first.container_id().to_string();
        world.fs().expire(&spec.model.container_name());
        world.fs().fail_next(FakeOp::Remove, 1);
        let failed = leaser.acquire(&spec);
        assert!(failed.is_err(), "{failed:?}");
        world.assert_record(&spec.model, &old);
        world.fs().fail_next(FakeOp::Inspect, 1);
        let result = first.release();
        assert!(
            matches!(result, Err(LifecycleError::Runtime(_))),
            "{result:?}"
        );
        world.assert_record(&spec.model, &old);
        assert_eq!(world.id_of(&spec.model), old);
    });
}

#[test]
fn c18_release_still_stops_the_container_after_the_heartbeat_thread_panicked() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("panicking-beat");
        let lease = acquire(&leaser, &spec);
        world.spy.beats_panic.store(true, Ordering::SeqCst);
        eventually("a heartbeat panics", || {
            world.spy.sabotaged.load(Ordering::SeqCst) > 0
        });
        assert_eq!(release(lease), Released::Stopped);
        assert_eq!(world.container(&spec.model), None);
    });
}

fn refuses_to_acquire(world: &World, spec: &ModelSpec) {
    let result = world.quiet().acquire(spec);
    assert!(matches!(result, Err(LifecycleError::Io(_))), "{result:?}");
    assert_eq!(world.spy.count(FakeOp::Run), 0);
    assert_eq!(world.spy.count(FakeOp::Remove), 0);
    world.assert_unheld(&spec.model);
}

#[test]
fn c20_an_empty_removal_record_fails_closed() {
    scenario(|world| {
        let spec = spec("empty-record");
        world.domain();
        fs::write(world.path(&spec.model, "removing"), " \n").expect("empty record");
        refuses_to_acquire(&world, &spec);
    });
}

#[test]
fn c20_an_unreadable_removal_record_fails_closed() {
    scenario(|world| {
        let spec = spec("directory-record");
        world.domain();
        fs::create_dir(world.path(&spec.model, "removing")).expect("record directory");
        refuses_to_acquire(&world, &spec);
    });
}

#[test]
fn c20_a_removal_that_cannot_be_recorded_is_not_started() {
    scenario(|world| {
        let spec = spec("unrecordable");
        let id = world.plant(&spec, ContainerState::Stopped);
        fs::create_dir(world.path(&spec.model, "removing.tmp")).expect("staging directory");
        refuses_to_acquire(&world, &spec);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

#[test]
fn c15_an_unreadable_store_record_fails_before_any_mutation() {
    scenario(|world| {
        let spec = spec("directory-store");
        world.domain();
        fs::create_dir(world.locks.join("store")).expect("store directory");
        refuses_to_acquire(&world, &spec);
    });
}

#[test]
fn c15_a_dangling_store_link_is_never_treated_as_a_first_write() {
    scenario(|world| {
        let spec = spec("dangling-store");
        world.domain();
        let target = world.locks.join("absent-store");
        std::os::unix::fs::symlink(&target, world.locks.join("store")).expect("dangling link");
        refuses_to_acquire(&world, &spec);
        assert!(!target.exists());
    });
}

#[test]
fn c20_a_staging_file_left_by_a_crash_does_not_block_a_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("leftover-staging");
        let old = world.plant(&spec, ContainerState::Stopped);
        let staged = world.path(&spec.model, "removing.tmp");
        fs::write(&staged, "half-written").expect("leftover staging file");
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert!(!staged.exists());
        world.assert_no_record(&spec.model);
        assert_eq!(release(lease), Released::Stopped);
    });
}
