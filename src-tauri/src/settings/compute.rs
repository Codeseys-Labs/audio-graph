use audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode;
use audio_graph_local_compute::{
    BackendCapability, ExecutionProfile, LocalComputeSettings, WorkloadKind, physical_cores,
    resolve_execution_profile,
};
use audio_graph_local_compute::{
    ComputeBackend, GpuPolicy, LocalResourceScheduler, MIB, PlatformVramProbe, Priority, Request,
    ResidentLease, ThreadPartition, VramBudget, VramProbe,
};

struct AdmissionProbe(Option<PlatformVramProbe>);

impl VramProbe for AdmissionProbe {
    fn sample(&self) -> Option<VramBudget> {
        self.0.as_ref()?.sample()
    }
}

pub(crate) fn scheduler() -> LocalResourceScheduler {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    LocalResourceScheduler::new(
        AdmissionProbe(None),
        system.total_memory(),
        physical_cores(),
    )
}

/// Unknown layer layout: reserve the entire checkpoint as one indivisible
/// offload unit rather than guessing an average layer size.
pub(crate) fn model_request(workload: WorkloadKind, bytes: u64, candle: bool) -> Request {
    let mut threads = ThreadPartition::default();
    let priority = match workload {
        WorkloadKind::Llm => {
            threads.llama = 1;
            Priority::P4Elastic
        }
        WorkloadKind::SttLive => {
            threads.whisper = 1;
            Priority::P1LiveStt
        }
        WorkloadKind::DiarizationLive => {
            threads.ort = 1;
            Priority::P2LiveDiarization
        }
        WorkloadKind::Decision => {
            if candle {
                threads.scoped_rayon = 1;
            } else {
                threads.ort = 1;
            }
            Priority::P3SystemOne
        }
        _ => unreachable!("unsupported model loader"),
    };
    Request {
        priority,
        gpu: GpuPolicy::PreferGpu,
        host_bytes: bytes.saturating_add(512 * MIB),
        gpu_overhead: 512 * MIB,
        layers: 1,
        bytes_per_layer: bytes.max(1),
        host_includes_weights: workload == WorkloadKind::Llm,
        threads,
    }
}

pub(crate) fn admit(
    scheduler: &LocalResourceScheduler,
    settings: &LocalComputeSettings,
    workload: WorkloadKind,
    backends: &[BackendCapability<'_>],
    request: Request,
) -> Result<(ExecutionProfile, ResidentLease), RuntimeErrorCode> {
    if backends.is_empty() {
        return admit_with_probe(
            scheduler,
            settings,
            workload,
            backends,
            request,
            &AdmissionProbe(None),
        );
    }
    // DirectML's default device is a DXGI ordinal. Other backend ordinals
    // cannot establish physical identity on multi-GPU systems.
    let inventory = crate::commands::hardware_inventory(env!("CARGO_PKG_VERSION"));
    let singleton = inventory.adapters.len() == 1;
    let directml = backends
        .iter()
        .any(|c| c.backend == ComputeBackend::DirectMl);
    let adapter = inventory.adapters.iter().find(|a| {
        settings
            .preferred_adapter_id
            .as_ref()
            .is_none_or(|id| id == &a.id)
            && (singleton || (directml && a.directml_available && a.platform_index == 0))
    });
    let probe = AdmissionProbe(adapter.map(PlatformVramProbe::for_inventory_adapter));
    let budget = probe.sample();
    let bindings: Vec<_> = backends
        .iter()
        .filter(|c| c.adapter_index == 0)
        .filter_map(|c| {
            let adapter = adapter?;
            let budget = budget?;
            let compatible = match c.backend {
                ComputeBackend::DirectMl => {
                    adapter.directml_available && adapter.platform_index == c.adapter_index
                }
                ComputeBackend::Cuda => singleton && adapter.vendor_id == Some(0x10de),
                ComputeBackend::Vulkan => singleton && adapter.vulkan_available,
                ComputeBackend::Metal => singleton && inventory.drivers.metal_available,
                ComputeBackend::CoreMl => singleton && inventory.drivers.metal_available,
                _ => false,
            };
            if !compatible {
                return None;
            }
            Some(BackendCapability {
                adapter_id: Some(&adapter.id),
                memory_bytes: Some(budget.total),
                ..*c
            })
        })
        .collect();
    admit_with_probe(scheduler, settings, workload, &bindings, request, &probe)
}

fn admit_with_probe(
    scheduler: &LocalResourceScheduler,
    settings: &LocalComputeSettings,
    workload: WorkloadKind,
    bindings: &[BackendCapability<'_>],
    mut request: Request,
    probe: &dyn VramProbe,
) -> Result<(ExecutionProfile, ResidentLease), RuntimeErrorCode> {
    let chosen = profile(settings, workload, bindings);
    if chosen.resolved_backend == ComputeBackend::Cpu {
        request.gpu = GpuPolicy::CpuOnly;
    }
    let lease = scheduler.admit_with_limits(request, probe, settings)?;
    let allocation = lease.allocation();
    let mut profile = resolve_execution_profile(
        settings,
        bindings,
        std::env::consts::OS,
        physical_cores(),
        workload,
        Some(&allocation),
    );
    if request.layers == 1
        && allocation.n_gpu_layers == 1
        && profile.resolved_backend != ComputeBackend::Cpu
    {
        profile.n_gpu_layers = audio_graph_local_compute::GpuLayerBudget::All;
    }
    log_placement(&profile);
    Ok((profile, lease))
}

/// Resolve against this loader's supported backends. Features for a different
/// inference library must never make a backend appear available here. Positive
/// memory limits are evaluated once the scheduler supplies an allocation.
pub(crate) fn profile(
    settings: &LocalComputeSettings,
    workload: WorkloadKind,
    backends: &[BackendCapability<'_>],
) -> ExecutionProfile {
    resolve_execution_profile(
        settings,
        backends,
        std::env::consts::OS,
        physical_cores(),
        workload,
        None,
    )
}

pub(crate) fn log_placement(profile: &ExecutionProfile) {
    if let Some(reason) = &profile.fallback_reason {
        log::warn!(
            "Local {:?} selected {:?}: {reason}",
            profile.workload,
            profile.resolved_backend
        );
    }
}

pub(crate) const ORT: &[BackendCapability<'static>] = &[
    #[cfg(feature = "gpu-cuda")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::Cuda),
    #[cfg(feature = "gpu-directml")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::DirectMl),
    #[cfg(feature = "gpu-coreml")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::CoreMl),
];

pub(crate) const CANDLE: &[BackendCapability<'static>] = &[
    #[cfg(feature = "gpu-cuda")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::Cuda),
    #[cfg(feature = "gpu-metal")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::Metal),
];

pub(crate) const GGML: &[BackendCapability<'static>] = &[
    #[cfg(target_os = "macos")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::Metal),
    #[cfg(feature = "gpu-vulkan")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::Vulkan),
    #[cfg(feature = "gpu-cuda")]
    BackendCapability::default_adapter(audio_graph_local_compute::ComputeBackend::Cuda),
];

/// Shared preference order for ggml backends so runtime selection agrees with the doctor
/// even when native ggml device enumeration lists CUDA before Vulkan.
#[cfg(any(feature = "llm-llama", feature = "asr-whisper", test))]
fn ggml_backend_rank(backend: audio_graph_local_compute::ComputeBackend) -> usize {
    use audio_graph_local_compute::ComputeBackend;
    match backend {
        ComputeBackend::Metal => 0,
        ComputeBackend::Vulkan => 1,
        ComputeBackend::Cuda => 2,
        _ => usize::MAX,
    }
}

/// Native ggml indices differ between Whisper (GPU-only ordinals) and llama
/// (all registered devices). Keep the index from the binding that will use it,
/// and order candidates by [`ggml_backend_rank`] so runtime and doctor agree.
#[cfg(any(feature = "llm-llama", feature = "asr-whisper"))]
fn ggml_devices(
    devices: impl IntoIterator<Item = (usize, String)>,
) -> Vec<(BackendCapability<'static>, usize)> {
    use audio_graph_local_compute::ComputeBackend;
    let mut entries: Vec<(BackendCapability<'static>, usize)> = Vec::new();
    for (index, name) in devices {
        let backend = if cfg!(feature = "gpu-cuda") && name.eq_ignore_ascii_case("cuda") {
            ComputeBackend::Cuda
        } else if cfg!(target_os = "macos") && name.eq_ignore_ascii_case("metal") {
            ComputeBackend::Metal
        } else if cfg!(feature = "gpu-vulkan") && name.eq_ignore_ascii_case("vulkan") {
            ComputeBackend::Vulkan
        } else {
            continue;
        };
        let adapter_index = entries.iter().filter(|(c, _)| c.backend == backend).count() as u32;
        entries.push((
            BackendCapability {
                backend,
                adapter_index,
                adapter_id: None,
                memory_bytes: None,
            },
            index,
        ));
    }
    entries.sort_by_key(|(cap, _)| ggml_backend_rank(cap.backend));
    entries
}

#[cfg(any(feature = "llm-llama", feature = "asr-whisper"))]
fn ggml_device_index(
    entries: &[(BackendCapability<'_>, usize)],
    profile: &ExecutionProfile,
    settings: &LocalComputeSettings,
) -> Option<usize> {
    entries
        .iter()
        .find(|(c, _)| {
            c.backend == profile.resolved_backend
                && settings.adapter_index.is_none_or(|i| i == c.adapter_index)
        })
        .map(|(_, idx)| *idx)
}

#[cfg(all(test, any(feature = "llm-llama", feature = "asr-whisper")))]
pub(crate) fn ggml_profile(
    settings: &LocalComputeSettings,
    workload: WorkloadKind,
    devices: impl IntoIterator<Item = (usize, String)>,
) -> (ExecutionProfile, Option<usize>) {
    let entries = ggml_devices(devices);
    let capabilities: Vec<_> = entries.iter().map(|(cap, _)| *cap).collect();
    let profile = profile(settings, workload, &capabilities);
    let index = ggml_device_index(&entries, &profile, settings);
    (profile, index)
}

#[cfg(any(feature = "llm-llama", feature = "asr-whisper"))]
pub(crate) fn ggml_admit(
    scheduler: &LocalResourceScheduler,
    settings: &LocalComputeSettings,
    workload: WorkloadKind,
    devices: impl IntoIterator<Item = (usize, String)>,
    request: Request,
) -> Result<(ExecutionProfile, Option<usize>, ResidentLease), RuntimeErrorCode> {
    let entries = ggml_devices(devices);
    let capabilities: Vec<BackendCapability<'static>> =
        entries.iter().map(|(cap, _)| *cap).collect();
    let (profile, lease) = admit(scheduler, settings, workload, &capabilities, request)?;
    let index = ggml_device_index(&entries, &profile, settings);
    Ok((profile, index, lease))
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_graph_local_compute::ComputeBackend;

    #[test]
    fn settings_profile_keeps_gpu_eligible_with_positive_vram_limits() {
        let backend = if cfg!(target_os = "macos") {
            ComputeBackend::Metal
        } else {
            ComputeBackend::Vulkan
        };
        let backends = [BackendCapability::default_adapter(backend)];
        let mut settings = LocalComputeSettings {
            vram_budget_mib: Some(512),
            max_vram_fraction: 0.25,
            ..Default::default()
        };
        let selected = profile(&settings, WorkloadKind::Llm, &backends);
        assert_eq!(selected.resolved_backend, backend);
        assert_eq!(selected.fallback_reason, None);
        settings.vram_budget_mib = Some(0);
        let zero = profile(&settings, WorkloadKind::Llm, &backends);
        assert_eq!(zero.resolved_backend, ComputeBackend::Cpu);
        assert!(
            zero.fallback_reason
                .unwrap()
                .contains("configured VRAM limit is zero")
        );
    }

    #[test]
    fn ggml_backend_rank_matches_doctor_order() {
        assert!(
            ggml_backend_rank(ComputeBackend::Metal) < ggml_backend_rank(ComputeBackend::Vulkan)
        );
        assert!(
            ggml_backend_rank(ComputeBackend::Vulkan) < ggml_backend_rank(ComputeBackend::Cuda)
        );
        for pair in GGML.windows(2) {
            assert!(ggml_backend_rank(pair[0].backend) < ggml_backend_rank(pair[1].backend));
        }
    }
}
#[cfg(test)]
mod admission_tests {
    use super::*;
    use audio_graph_local_compute::{GpuLayerBudget, MemoryKind};

    #[derive(Clone, Copy)]
    struct Probe;
    impl VramProbe for Probe {
        fn sample(&self) -> Option<VramBudget> {
            Some(VramBudget {
                adapter_id: 0,
                kind: MemoryKind::Discrete,
                total: 8192 * MIB,
                free: 8192 * MIB,
            })
        }
    }

    #[test]
    fn cpu_only_gguf_charges_one_checkpoint_and_host_overhead() {
        let gib = 1024 * MIB;
        let scheduler = LocalResourceScheduler::new(AdmissionProbe(None), 12 * gib, 8);
        let (_, lease) = admit_with_probe(
            &scheduler,
            &LocalComputeSettings::default(),
            WorkloadKind::Llm,
            &[],
            model_request(WorkloadKind::Llm, 8 * gib, false),
            &AdmissionProbe(None),
        )
        .unwrap();
        assert_eq!(lease.allocation().ram, 8 * gib + 512 * MIB);
        assert_eq!(lease.allocation().vram, 0);
    }

    #[test]
    fn unified_gpu_spills_gguf_when_only_one_copy_fits_host_ram() {
        struct Unified;
        impl VramProbe for Unified {
            fn sample(&self) -> Option<VramBudget> {
                Some(VramBudget {
                    adapter_id: 0,
                    kind: MemoryKind::Unified,
                    total: 32 << 30,
                    free: 32 << 30,
                })
            }
        }
        let scheduler = LocalResourceScheduler::new(Unified, 12 << 30, 8);
        let lease = scheduler
            .admit(model_request(WorkloadKind::Llm, 8 << 30, false))
            .unwrap();
        assert_eq!(lease.allocation().ram, (8 << 30) + 512 * MIB);
        assert_eq!(lease.allocation().vram, 0);
    }

    #[test]
    fn llm_fallback_estimate_spills_and_releases_pending_reservation() {
        let scheduler = LocalResourceScheduler::new(Probe, 16 * 1024 * MIB, 8);
        let backend = if cfg!(target_os = "macos") {
            ComputeBackend::Metal
        } else {
            ComputeBackend::Vulkan
        };
        let bindings = [BackendCapability {
            memory_bytes: Some(8192 * MIB),
            ..BackendCapability::default_adapter(backend)
        }];
        let request = model_request(WorkloadKind::Llm, 1024 * MIB, false);
        let mut settings = LocalComputeSettings {
            backend,
            vram_budget_mib: Some(2048),
            max_vram_fraction: 0.5,
            ..Default::default()
        };
        let (profile, mut lease) = admit_with_probe(
            &scheduler,
            &settings,
            WorkloadKind::Llm,
            &bindings,
            request,
            &Probe,
        )
        .unwrap();
        assert_eq!(profile.n_gpu_layers, GpuLayerBudget::All);
        let pending = scheduler.try_snapshot().unwrap();
        assert_eq!(pending.pending_vram_bytes, 1536 * MIB);
        assert_eq!(pending.reserved_ram_bytes, 1536 * MIB);
        assert_eq!(pending.reserved_threads, 1);
        lease.mark_loaded();
        assert_eq!(scheduler.try_snapshot().unwrap().pending_vram_bytes, 0);
        settings.vram_budget_mib = Some(1024);
        let (profile, spilled) = admit_with_probe(
            &scheduler,
            &settings,
            WorkloadKind::Llm,
            &bindings,
            request,
            &Probe,
        )
        .unwrap();
        assert_eq!(profile.n_gpu_layers, GpuLayerBudget::None);
        assert_eq!(profile.resolved_backend, ComputeBackend::Cpu);
        assert_eq!(spilled.allocation().vram, 0);
        drop((lease, spilled));
        settings.vram_budget_mib = None;
        settings.max_vram_fraction = 0.1;
        let (profile, pending) = admit_with_probe(
            &scheduler,
            &settings,
            WorkloadKind::Llm,
            &bindings,
            request,
            &Probe,
        )
        .unwrap();
        assert_eq!(profile.n_gpu_layers, GpuLayerBudget::None);
        drop(pending);
        let ledger = scheduler.try_snapshot().unwrap();
        assert_eq!(
            (
                ledger.active_residents,
                ledger.reserved_ram_bytes,
                ledger.reserved_threads,
                ledger.reserved_vram_bytes,
                ledger.pending_vram_bytes
            ),
            (0, 0, 0, 0, 0)
        );
        settings.max_vram_fraction = 0.5;
        let (_, failed_load) = admit_with_probe(
            &scheduler,
            &settings,
            WorkloadKind::Llm,
            &bindings,
            request,
            &Probe,
        )
        .unwrap();
        assert_eq!(
            scheduler.try_snapshot().unwrap().pending_vram_bytes,
            1536 * MIB
        );
        drop(failed_load);
        assert_eq!(scheduler.try_snapshot().unwrap().pending_vram_bytes, 0);
    }
}
