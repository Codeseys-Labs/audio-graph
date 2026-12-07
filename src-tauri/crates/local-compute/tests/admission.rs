use audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode::*;
use audio_graph_local_compute::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

const GIB: u64 = 1024 * MIB;

#[derive(Clone)]
struct Probe(Arc<Mutex<Option<VramBudget>>>);
impl Probe {
    fn new(kind: MemoryKind, total: u64, free: u64) -> Self {
        Self(Arc::new(Mutex::new(Some(VramBudget {
            adapter_id: 0,
            kind,
            total,
            free,
        }))))
    }
    fn free(&self, free: u64) {
        self.0.lock().unwrap().as_mut().unwrap().free = free;
    }
}
impl VramProbe for Probe {
    fn sample(&self) -> Option<VramBudget> {
        *self.0.lock().unwrap()
    }
}

fn request(priority: Priority) -> Request {
    Request {
        priority,
        gpu: GpuPolicy::PreferGpu,
        host_bytes: 64 * MIB,
        gpu_overhead: 0,
        layers: 1,
        bytes_per_layer: GIB,
        host_includes_weights: false,
        threads: ThreadPartition {
            llama: 1,
            ..Default::default()
        },
    }
}

#[test]
fn ledger_counts_loaded_pending_and_parked_reservations() {
    for kind in [MemoryKind::Discrete, MemoryKind::Unified] {
        let scheduler =
            LocalResourceScheduler::new(Probe::new(kind, 16 * GIB, 16 * GIB), 16 * GIB, 8);
        let reader = scheduler.clone();
        let r = request(Priority::P4Elastic);
        let mut active = scheduler.admit(r).unwrap();
        active.mark_loaded();
        let pending = scheduler.admit(Request { layers: 2, ..r }).unwrap();
        let parked = scheduler
            .admit(Request { layers: 3, ..r })
            .unwrap()
            .park(());
        let expected_ram = 3 * 64 * MIB
            + if kind == MemoryKind::Unified {
                6 * GIB
            } else {
                0
            };
        assert_eq!(
            reader.try_snapshot(),
            Some(ResourceLedgerSnapshot {
                reserved_vram_bytes: 6 * GIB,
                pending_vram_bytes: 2 * GIB,
                reserved_ram_bytes: expected_ram,
                reserved_threads: 3,
                active_residents: 2,
                idle_residents: 1,
            })
        );
        assert_eq!(parked.unload(), Ok(true));
        assert_eq!(parked.unload(), Ok(false));
        let remaining = reader.try_snapshot().unwrap();
        assert_eq!(remaining.reserved_vram_bytes, 3 * GIB);
        assert_eq!(remaining.pending_vram_bytes, 2 * GIB);
        assert_eq!(remaining.reserved_threads, 2);
        drop((active, pending, parked));
        assert_eq!(reader.try_snapshot().unwrap().reserved_vram_bytes, 0);
    }
}

#[test]
fn discrete_profiles_choose_whole_layers_after_context_and_driver_margin() {
    for (gb, layers) in [(4, 2), (8, 6), (16, 14), (32, 24)] {
        let probe = Probe::new(MemoryKind::Discrete, gb * GIB, gb / 2 * GIB);
        let scheduler = LocalResourceScheduler::new(probe, 16 * GIB, 8);
        let lease = scheduler
            .admit(Request {
                layers: 24,
                bytes_per_layer: 512 * MIB,
                gpu_overhead: 512 * MIB,
                ..request(Priority::P4Elastic)
            })
            .unwrap();
        let allocation = lease.allocation();
        assert_eq!(allocation.n_gpu_layers, layers);
        assert_eq!(allocation.vram, (1 + u64::from(layers)) * 512 * MIB);
        assert_eq!(
            allocation.ram,
            64 * MIB + u64::from(24 - layers) * 512 * MIB
        );
    }
}

#[test]
fn live_pressure_and_inflight_loads_spill_to_cpu_or_return_closed_errors() {
    let probe = Probe::new(MemoryKind::Discrete, 8 * GIB, 2 * GIB);
    let scheduler = LocalResourceScheduler::new(probe.clone(), 4 * GIB, 8);
    let r = request(Priority::P1LiveStt);
    let mut first = scheduler.admit(r).unwrap();
    let spilled = scheduler.admit(r).unwrap();
    assert_eq!(
        (spilled.allocation().vram, spilled.allocation().ram),
        (0, GIB + 64 * MIB)
    );
    drop(spilled);
    let required = Request {
        gpu: GpuPolicy::RequireFullOffload,
        ..r
    };
    assert_eq!(scheduler.admit(required).err(), Some(LocalVramExhausted));
    // The first load is now reflected in the driver. New headroom is usable
    // without deducting that load a second time.
    first.mark_loaded();
    assert_eq!(
        scheduler.admit(required).unwrap().allocation().n_gpu_layers,
        1
    );
    probe.free(512 * MIB);
    assert_eq!(scheduler.admit(required).err(), Some(LocalVramExhausted));
    probe.free(511 * MIB);
    assert_eq!(scheduler.admit(r).unwrap().allocation().n_gpu_layers, 0);
    *probe.0.lock().unwrap() = None;
    assert_eq!(scheduler.admit(required).err(), Some(LocalVramExhausted));
    assert_eq!(
        scheduler
            .admit(Request {
                host_bytes: 4 * GIB,
                ..r
            })
            .err(),
        Some(LocalResourceBusy)
    );
}

#[test]
fn apple_unified_cap_and_shared_host_pool_are_both_enforced() {
    let total = 16 * GIB;
    let cap = total * 3 / 5;
    let probe = Probe::new(MemoryKind::Unified, total, total);
    let scheduler = LocalResourceScheduler::new(probe.clone(), total, 8);
    let exact = Request {
        bytes_per_layer: cap,
        host_bytes: 0,
        gpu: GpuPolicy::RequireFullOffload,
        ..request(Priority::P3SystemOne)
    };
    assert_eq!(
        scheduler
            .admit(Request {
                bytes_per_layer: cap + 1,
                ..exact
            })
            .err(),
        Some(LocalVramExhausted)
    );
    // Low live free unified memory still preserves the 512 MiB OS margin.
    probe.free(GIB);
    assert_eq!(
        scheduler
            .admit(Request {
                bytes_per_layer: 512 * MIB + 1,
                ..exact
            })
            .err(),
        Some(LocalVramExhausted)
    );
    assert_eq!(
        scheduler
            .admit(Request {
                bytes_per_layer: 512 * MIB,
                ..exact
            })
            .unwrap()
            .allocation()
            .vram,
        512 * MIB
    );
    probe.free(total);
    let resident = scheduler.admit(exact).unwrap();
    assert_eq!(resident.allocation().vram, cap);
    assert_eq!(
        scheduler
            .admit(Request {
                bytes_per_layer: 1,
                ..exact
            })
            .err(),
        Some(LocalVramExhausted)
    );
    *probe.0.lock().unwrap() = None;
    let cpu = Request {
        layers: 0,
        host_bytes: total - cap,
        gpu: GpuPolicy::CpuOnly,
        ..exact
    };
    let rest = scheduler.admit(cpu).unwrap();
    assert_eq!(
        scheduler
            .admit(Request {
                host_bytes: 1,
                ..cpu
            })
            .err(),
        Some(LocalResourceBusy)
    );
    drop(rest);
    drop(resident);
    assert!(
        scheduler
            .admit(Request {
                host_bytes: total,
                ..cpu
            })
            .is_ok()
    );
}

#[test]
fn priority_protects_active_equal_and_higher_residents_and_pins_cpu_vad() {
    use Priority::*;
    let tiers = [
        P1LiveStt,
        P2LiveDiarization,
        P3SystemOne,
        P4Elastic,
        P5PostSession,
    ];
    let probe = Probe::new(MemoryKind::Discrete, 8 * GIB, 8 * GIB);
    for owner in tiers {
        for incoming in tiers {
            let scheduler = LocalResourceScheduler::new(probe.clone(), 128 * MIB, 3);
            let resident = scheduler.admit(request(owner)).unwrap();
            assert_eq!(
                scheduler.admit(request(incoming)).err(),
                Some(LocalResourceBusy)
            );
            let parked = resident.park(42u8);
            let result = scheduler.admit(request(incoming));
            let may_evict = incoming < owner
                || (incoming == P5PostSession && matches!(owner, P3SystemOne | P4Elastic));
            assert_eq!(result.is_ok(), may_evict);
            assert_eq!(
                parked.resume().map(|(value, _)| value),
                (!may_evict).then_some(42)
            );
        }
    }
    let scheduler = LocalResourceScheduler::new(probe, 128 * MIB, 3);
    let vad = Request {
        priority: P0PinnedVad,
        gpu: GpuPolicy::CpuOnly,
        layers: 0,
        threads: ThreadPartition::default(),
        ..request(P0PinnedVad)
    };
    let guard = scheduler.admit(vad).unwrap();
    assert_eq!(guard.allocation().vram, 0);
    let pinned = guard.park(());
    assert_eq!(scheduler.admit(vad).err(), Some(LocalResourceBusy));
    let stt = scheduler.admit(request(P1LiveStt)).unwrap();
    assert!(pinned.resume().is_some());
    drop(stt);
}

#[test]
fn diarization_preserves_one_gib_headroom() {
    let probe = Probe::new(MemoryKind::Discrete, 8 * GIB, 2 * GIB + 512 * MIB);
    let scheduler = LocalResourceScheduler::new(probe.clone(), 8 * GIB, 8);
    let r = request(Priority::P2LiveDiarization);
    assert_eq!(scheduler.admit(r).unwrap().allocation().n_gpu_layers, 1);
    probe.free(2 * GIB + 512 * MIB - 1);
    assert_eq!(scheduler.admit(r).unwrap().allocation().n_gpu_layers, 0);
}

#[test]
fn thread_partitions_are_bounded_and_all_charges_release_on_drop() {
    for (cores, workers) in [(1, 1), (2, 1), (4, 2), (8, 6), (16, 14)] {
        let scheduler = LocalResourceScheduler::new(Probe(Arc::default()), 64 * MIB, cores);
        let threads = if workers < 4 {
            ThreadPartition {
                whisper: workers,
                ..Default::default()
            }
        } else {
            ThreadPartition {
                whisper: 2,
                llama: workers - 4,
                ort: 1,
                scoped_rayon: 1,
            }
        };
        let r = Request {
            threads,
            layers: 0,
            ..request(Priority::P5PostSession)
        };
        let lease = scheduler.admit(r).unwrap();
        assert_eq!(lease.allocation().threads, threads);
        assert_eq!(
            scheduler.admit(Request { host_bytes: 0, ..r }).err(),
            Some(LocalResourceBusy)
        );
        drop(lease);
        assert!(scheduler.admit(r).is_ok());
    }
}

#[test]
fn refresh_lru_and_unload_only_the_oldest_eligible_payload() {
    struct Model(Arc<AtomicBool>);
    impl Drop for Model {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let scheduler = LocalResourceScheduler::new(
        Probe::new(MemoryKind::Discrete, 8 * GIB, 8 * GIB),
        4 * GIB,
        4,
    );
    let r = request(Priority::P4Elastic);
    let a = Arc::new(AtomicBool::new(false));
    let b = Arc::new(AtomicBool::new(false));
    let first = scheduler.admit(r).unwrap().park(Model(a.clone()));
    let second = scheduler.admit(r).unwrap().park(Model(b.clone()));
    let (model, guard) = first.resume().unwrap();
    let first = guard.park(model);
    let urgent = scheduler.admit(request(Priority::P1LiveStt)).unwrap();
    assert!(b.load(Ordering::SeqCst));
    assert!(!a.load(Ordering::SeqCst));
    assert!(second.resume().is_none());
    drop(first);
    assert!(a.load(Ordering::SeqCst));
    drop(urgent);
}

#[test]
fn explicit_unload_reports_busy_until_the_competing_destructor_releases_the_lease() {
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    struct Model(SyncSender<()>, Receiver<()>);
    impl Drop for Model {
        fn drop(&mut self) {
            let _ = self.0.send(());
            let _ = self.1.recv_timeout(std::time::Duration::from_secs(5));
        }
    }
    let scheduler = LocalResourceScheduler::new(
        Probe::new(MemoryKind::Discrete, 8 * GIB, 8 * GIB),
        8 * GIB,
        3,
    );
    let (entered, dropping) = sync_channel(1);
    let (release, resume) = sync_channel(1);
    let parked = scheduler
        .admit(request(Priority::P4Elastic))
        .unwrap()
        .park(Model(entered, resume));
    std::thread::scope(|scope| {
        let high = scope.spawn(|| scheduler.admit(request(Priority::P1LiveStt)).unwrap());
        dropping
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let result = parked.unload();
        let during = scheduler.try_snapshot().unwrap();
        release.send(()).unwrap();
        let active = high.join().unwrap();
        assert_eq!(result, Err(LocalResourceBusy));
        assert_eq!(during.reserved_vram_bytes, GIB);
        assert_eq!(parked.unload(), Ok(false));
        assert_eq!(
            scheduler.try_snapshot().unwrap().reserved_vram_bytes,
            active.allocation().vram
        );
    });
}

#[test]
fn eviction_rechecks_real_free_memory_and_keeps_teardown_charged() {
    struct Unload(LocalResourceScheduler, Probe);
    impl Drop for Unload {
        fn drop(&mut self) {
            // Re-enter on the sole worker while the model is being destroyed.
            assert_eq!(
                self.0.admit(request(Priority::P1LiveStt)).err(),
                Some(LocalResourceBusy)
            );
            // Another application took the heap before admission could retry.
            self.1.free(0);
        }
    }
    let probe = Probe::new(MemoryKind::Discrete, 4 * GIB, 4 * GIB);
    let scheduler = LocalResourceScheduler::new(probe.clone(), 2 * GIB, 3);
    let idle = scheduler
        .admit(request(Priority::P4Elastic))
        .unwrap()
        .park(Unload(scheduler.clone(), probe));
    let urgent = scheduler.admit(request(Priority::P1LiveStt)).unwrap();
    assert_eq!(urgent.allocation().vram, 0);
    assert!(idle.resume().is_none());
}

#[test]
fn impossible_request_does_not_flush_the_cache() {
    let scheduler = LocalResourceScheduler::new(Probe(Arc::default()), 2 * GIB, 4);
    let idle = scheduler
        .admit(request(Priority::P4Elastic))
        .unwrap()
        .park(());
    let impossible = Request {
        host_bytes: u64::MAX,
        ..request(Priority::P1LiveStt)
    };
    assert_eq!(scheduler.admit(impossible).err(), Some(LocalResourceBusy));
    assert!(idle.resume().is_some());
}

#[test]
fn unified_spill_avoids_gpu_context_that_would_exhaust_host_ram() {
    let probe = Probe::new(MemoryKind::Unified, 16 * GIB, 16 * GIB);
    let scheduler = LocalResourceScheduler::new(probe, 2 * GIB, 4);
    let lease = scheduler
        .admit(Request {
            host_bytes: GIB,
            gpu_overhead: 512 * MIB,
            ..request(Priority::P4Elastic)
        })
        .unwrap();
    assert_eq!(
        (lease.allocation().vram, lease.allocation().ram),
        (0, 2 * GIB)
    );
}

#[test]
fn simultaneous_loads_cannot_claim_the_same_live_headroom() {
    let scheduler = LocalResourceScheduler::new(
        Probe::new(MemoryKind::Discrete, 8 * GIB, 2 * GIB),
        8 * GIB,
        8,
    );
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        let loads: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    scheduler.admit(Request {
                        gpu: GpuPolicy::RequireFullOffload,
                        ..request(Priority::P1LiveStt)
                    })
                })
            })
            .collect();
        // Retain all successful leases until every worker has attempted admission.
        let results: Vec<_> = loads
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter_map(|r| r.as_ref().err())
                .filter(|&&e| e == LocalVramExhausted)
                .count(),
            3
        );
    });
}

#[test]
fn other_adapter_neither_charges_headroom_nor_projects_eviction() {
    let a = Probe::new(MemoryKind::Discrete, 2 * GIB, 2 * GIB);
    let b = Probe::new(MemoryKind::Discrete, 2 * GIB, 2 * GIB);
    b.0.lock().unwrap().as_mut().unwrap().adapter_id = 1;
    let scheduler = LocalResourceScheduler::new(a, 8 * GIB, 4);
    let low = Request {
        bytes_per_layer: 1536 * MIB,
        gpu: GpuPolicy::RequireFullOffload,
        ..request(Priority::P4Elastic)
    };
    let high = Request {
        priority: Priority::P1LiveStt,
        ..low
    };
    let settings = LocalComputeSettings {
        max_vram_fraction: 1.0,
        ..Default::default()
    };
    let first = scheduler.admit(low).unwrap();
    let second = scheduler.admit_with_limits(high, &b, &settings).unwrap();
    assert_eq!(
        scheduler.try_snapshot().unwrap().pending_vram_bytes,
        3072 * MIB
    );
    drop(second);
    let idle = first.park(());
    b.free(512 * MIB);
    assert_eq!(
        scheduler.admit_with_limits(high, &b, &settings).err(),
        Some(LocalVramExhausted)
    );
    assert!(idle.resume().is_some());
}
