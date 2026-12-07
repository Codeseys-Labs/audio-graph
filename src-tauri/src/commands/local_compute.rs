use super::{AppResult, AppState};
use crate::{
    decision::route::{DecisionRoute, EngineKind, route_by_id, select_shadow_route},
    settings::{AppSettings, AsrProvider, DiarizationMode, LlmProvider, compute},
};
use audio_graph_local_compute::{
    CachedHardwareProbe, ComputeBackend, ExecutionProfile, GpuAdapterInfo, HardwareInventory,
    LocalComputeSettings, LocalResourceScheduler, PlatformVramProbe, ResourceLedgerSnapshot,
    VramBudget, VramProbe, WorkloadKind, select_execution_profile_with_inventory,
};
use serde::Serialize;
use std::sync::LazyLock;
use tauri::Manager;

static HARDWARE: LazyLock<CachedHardwareProbe> = LazyLock::new(Default::default);

pub(crate) fn hardware_inventory(version: &str) -> HardwareInventory {
    HARDWARE.inventory(version)
}

#[derive(Serialize)]
pub struct LocalComputeStatus {
    inventory: HardwareInventory,
    /// Projections for the current settings, independent of model residency.
    profiles: Vec<ExecutionProfile>,
    vram_budget_adapter_id: Option<String>,
    vram_budget: Option<VramBudget>,
    host_memory: Option<HostMemory>,
    /// Scheduler reservations only. Unknown while admission holds its state lock.
    ledger: Option<ResourceLedgerSnapshot>,
    /// Unknown when the model slot is busy.
    llm_resident: Option<bool>,
    degraded_notice: Option<String>,
    settings: LocalComputeSettings,
}

#[derive(Serialize)]
struct HostMemory {
    total_bytes: u64,
    available_bytes: u64,
}

fn select_telemetry_adapter<'a>(
    settings: &LocalComputeSettings,
    profiles: &[ExecutionProfile],
    adapters: &'a [GpuAdapterInfo],
) -> Option<&'a GpuAdapterInfo> {
    let selected = profiles
        .iter()
        .find_map(|p| p.adapter_id.as_deref())
        .or(settings.preferred_adapter_id.as_deref());
    match selected {
        Some(id) => adapters.iter().find(|a| a.id == id),
        None => match settings.adapter_index {
            None => adapters.first(),
            Some(index)
                if profiles
                    .iter()
                    .any(|p| p.resolved_backend == ComputeBackend::DirectMl) =>
            {
                adapters
                    .iter()
                    .find(|a| a.directml_available && a.platform_index == index)
            }
            Some(_) => None,
        },
    }
}

fn build_local_compute_status(
    app: &AppSettings,
    inventory: HardwareInventory,
    route: Option<&DecisionRoute>,
    scheduler: Option<&LocalResourceScheduler>,
) -> LocalComputeStatus {
    use WorkloadKind::*;
    let settings = &app.local_compute;
    let mut profiles = Vec::with_capacity(9);
    let mut degraded = Vec::new();
    for workload in [
        Vad,
        SttLive,
        SttBatch,
        DiarizationLive,
        DiarizationRefine,
        Llm,
        Decision,
        Embeddings,
        Tts,
    ] {
        let backends = match workload {
            SttLive | SttBatch if cfg!(feature = "asr-whisper") => compute::GGML,
            Llm if cfg!(feature = "llm-llama") => compute::GGML,
            DiarizationLive if cfg!(feature = "diarization") => compute::ORT,
            Decision => route.map_or(&[][..], DecisionRoute::compiled_backends),
            _ => &[],
        };
        let mut profile =
            select_execution_profile_with_inventory(settings, &inventory, workload, backends);
        if workload == Decision
            && let Some(r) = route
        {
            r.set_precision(&mut profile);
        }
        let requested = settings
            .per_workload_override
            .get(&workload)
            .copied()
            .unwrap_or(settings.backend);
        let enabled = match workload {
            SttLive | SttBatch => matches!(app.asr_provider, AsrProvider::LocalWhisper),
            DiarizationLive | DiarizationRefine => matches!(
                app.diarization.mode,
                DiarizationMode::Hybrid | DiarizationMode::Local
            ),
            Llm => matches!(app.llm_provider, LlmProvider::LocalLlama),
            Decision => {
                app.decision_routes.shadow_enabled
                    && route.is_some_and(|r| {
                        matches!(r.engine, EngineKind::NativeD3 | EngineKind::NativeLaya)
                    })
            }
            _ => false,
        };
        if (enabled || !matches!(requested, ComputeBackend::Auto | ComputeBackend::Cpu))
            && profile.resolved_backend == ComputeBackend::Cpu
            && let Some(reason) = &profile.fallback_reason
        {
            degraded.push(format!("{workload:?} ({reason})"));
        }
        profiles.push(profile);
    }
    LocalComputeStatus {
        ledger: scheduler.and_then(LocalResourceScheduler::try_snapshot),
        inventory,
        profiles,
        settings: settings.clone(),
        degraded_notice: (!degraded.is_empty())
            .then(|| format!("CPU fallback: {}", degraded.join(", "))),
        host_memory: None,
        vram_budget: None,
        vram_budget_adapter_id: None,
        llm_resident: None,
    }
}

pub(super) fn collect(app: &tauri::AppHandle) -> AppResult<LocalComputeStatus> {
    let inventory = hardware_inventory(&app.package_info().version.to_string());
    let state = app.state::<AppState>();
    let settings = state
        .app_settings
        .read()
        .map_err(|_| "Settings unavailable".to_string())?
        .clone();
    let models_dir = crate::models::resolve_models_dir(app).ok();
    let route = settings
        .decision_routes
        .live_assist_route_id
        .as_deref()
        .or_else(|| select_shadow_route(&settings.decision_routes, models_dir.as_deref()?))
        .and_then(route_by_id);
    let mut status = build_local_compute_status(
        &settings,
        inventory,
        route,
        Some(&state.local_resource_scheduler),
    );
    // A busy slot is unknown. Never queue the diagnostic behind inference.
    status.llm_resident = state.llm_engine.try_lock().ok().map(|slot| {
        slot.resident
            .as_ref()
            .is_some_and(crate::llm::LlmEngine::is_loaded)
    });
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    if system.total_memory() != 0 {
        status.host_memory = Some(HostMemory {
            total_bytes: system.total_memory(),
            available_bytes: system.available_memory(),
        });
    }
    let adapter = select_telemetry_adapter(
        &settings.local_compute,
        &status.profiles,
        &status.inventory.adapters,
    );
    if let Some(a) = adapter
        && let Some(b) = PlatformVramProbe::for_inventory_adapter(a).sample()
    {
        status.vram_budget = Some(b);
        status.vram_budget_adapter_id = Some(a.id.clone());
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_reads_the_same_ledger_as_app_admission() {
        use audio_graph_local_compute::{GpuPolicy, Priority, Request, ThreadPartition};
        let state = AppState::new();
        let status = || {
            build_local_compute_status(
                &AppSettings::default(),
                HardwareInventory::default(),
                None,
                Some(&state.local_resource_scheduler),
            )
        };
        assert_eq!(status().ledger.unwrap().active_residents, 0);
        let mut lease = state
            .local_resource_scheduler
            .admit(Request {
                priority: Priority::P4Elastic,
                gpu: GpuPolicy::CpuOnly,
                host_bytes: 4096,
                gpu_overhead: 0,
                layers: 0,
                bytes_per_layer: 0,
                host_includes_weights: false,
                threads: ThreadPartition {
                    llama: 1,
                    ..Default::default()
                },
            })
            .unwrap();
        lease.mark_loaded();
        let ledger = status().ledger.unwrap();
        assert_eq!(ledger.reserved_ram_bytes, 4096);
        assert_eq!(ledger.reserved_threads, 1);
        assert_eq!(ledger.active_residents, 1);
        drop(lease);
        let ledger = status().ledger.unwrap();
        assert_eq!(ledger.reserved_ram_bytes, 0);
        assert_eq!(ledger.reserved_vram_bytes, 0);
        assert_eq!(ledger.pending_vram_bytes, 0);
        assert_eq!(ledger.reserved_threads, 0);
        assert_eq!(ledger.active_residents, 0);
    }

    #[test]
    fn doctor_uses_unbound_projections_for_pinned_local_workloads() {
        use WorkloadKind::*;
        let mut app = AppSettings::default();
        app.local_compute.preferred_adapter_id = Some("gpu".into());
        let inventory = HardwareInventory {
            os: std::env::consts::OS.into(),
            adapters: vec![audio_graph_local_compute::GpuAdapterInfo {
                id: "gpu".into(),
                directml_available: true,
                vulkan_available: true,
                ..Default::default()
            }],
            cpu: audio_graph_local_compute::CpuInfo {
                physical_cores: audio_graph_local_compute::physical_cores(),
                ..Default::default()
            },
            ..Default::default()
        };
        let status = build_local_compute_status(&app, inventory, None, None);
        for workload in [DiarizationLive, Llm, SttLive, SttBatch] {
            let settings = &app.local_compute;
            let runtime = match workload {
                DiarizationLive if cfg!(feature = "diarization") => {
                    compute::profile(settings, workload, compute::ORT)
                }
                #[cfg(any(feature = "asr-whisper", feature = "llm-llama"))]
                Llm | SttLive | SttBatch
                    if (workload == Llm && cfg!(feature = "llm-llama"))
                        || (workload != Llm && cfg!(feature = "asr-whisper")) =>
                {
                    let devices = ["Vulkan", "Metal", "CUDA"]
                        .into_iter()
                        .map(str::to_owned)
                        .enumerate();
                    compute::ggml_profile(settings, workload, devices).0
                }
                _ => compute::profile(settings, workload, &[]),
            };
            let doctor = status
                .profiles
                .iter()
                .find(|p| p.workload == workload)
                .unwrap();
            assert_eq!(doctor, &runtime);
            assert_eq!(doctor.resolved_backend, ComputeBackend::Cpu);
            assert!(
                doctor
                    .fallback_reason
                    .as_deref()
                    .unwrap()
                    .contains("adapter")
            );
        }
    }

    #[test]
    fn doctor_auto_notice_tracks_enabled_local_workloads() {
        let mut app = AppSettings {
            asr_provider: AsrProvider::LocalWhisper,
            llm_provider: LlmProvider::LocalLlama,
            ..Default::default()
        };
        let status = build_local_compute_status(&app, HardwareInventory::default(), None, None);
        let notice = status.degraded_notice.unwrap();
        assert!(notice.contains("SttLive") && notice.contains("Llm"));
        assert!(!notice.contains("Vad") && !notice.contains("Tts"));
        app.local_compute.performance_tier = audio_graph_local_compute::PerformanceTier::LowPower;
        assert!(
            build_local_compute_status(&app, HardwareInventory::default(), None, None)
                .degraded_notice
                .is_none()
        );
    }

    #[test]
    fn doctor_resolves_all_workloads_and_reports_requested_cpu_fallbacks() {
        let mut app = AppSettings::default();
        app.local_compute.backend = ComputeBackend::Cpu;
        app.local_compute
            .per_workload_override
            .insert(WorkloadKind::Llm, ComputeBackend::Cuda);
        let status = build_local_compute_status(&app, HardwareInventory::default(), None, None);
        let workloads: std::collections::BTreeSet<_> =
            status.profiles.iter().map(|p| p.workload).collect();
        assert_eq!(workloads.len(), 9);
        assert_eq!(status.profiles.len(), 9);
        assert!(
            status
                .profiles
                .iter()
                .all(|p| p.resolved_backend == ComputeBackend::Cpu)
        );
        let llm = status
            .profiles
            .iter()
            .find(|p| p.workload == WorkloadKind::Llm)
            .unwrap();
        assert_eq!(
            status.degraded_notice.unwrap(),
            format!(
                "CPU fallback: Llm ({})",
                llm.fallback_reason.as_deref().unwrap()
            )
        );
        assert_eq!(status.settings, app.local_compute);
        app.local_compute.per_workload_override.clear();
        assert!(
            build_local_compute_status(&app, HardwareInventory::default(), None, None)
                .degraded_notice
                .is_none()
        );
    }

    #[test]
    fn runtime_ggml_order_matches_doctor_when_cuda_precedes_vulkan() {
        let app = AppSettings::default();
        let inventory = HardwareInventory {
            os: std::env::consts::OS.into(),
            adapters: vec![GpuAdapterInfo {
                id: "nvidia-gpu".into(),
                vendor_id: Some(0x10de),
                vulkan_available: true,
                directml_available: true,
                ..Default::default()
            }],
            drivers: audio_graph_local_compute::DriverCapabilities {
                cuda_runtime_eligible: true,
                metal_available: cfg!(target_os = "macos"),
                ..Default::default()
            },
            cpu: audio_graph_local_compute::CpuInfo {
                physical_cores: audio_graph_local_compute::physical_cores(),
                ..Default::default()
            },
            ..Default::default()
        };
        let status = build_local_compute_status(&app, inventory, None, None);
        assert_eq!(status.profiles.len(), 9);
        #[cfg(any(feature = "llm-llama", feature = "asr-whisper"))]
        {
            let workload = if cfg!(feature = "llm-llama") {
                WorkloadKind::Llm
            } else {
                WorkloadKind::SttLive
            };
            // Native ggml enumerates CUDA (0) before Vulkan (1) and Metal (2).
            let devices = [
                (0, "CUDA".into()),
                (1, "Vulkan".into()),
                (2, "Metal".into()),
            ];
            let (runtime, device_idx) =
                compute::ggml_profile(&app.local_compute, workload, devices);
            let doctor = status
                .profiles
                .iter()
                .find(|p| p.workload == workload)
                .unwrap();
            assert_eq!(runtime.resolved_backend, doctor.resolved_backend);
            match runtime.resolved_backend {
                ComputeBackend::Metal => assert_eq!(device_idx, Some(2)),
                ComputeBackend::Vulkan => assert_eq!(device_idx, Some(1)),
                ComputeBackend::Cuda => assert_eq!(device_idx, Some(0)),
                ComputeBackend::Cpu => assert_eq!(device_idx, None),
                other => panic!("unexpected ggml backend: {other:?}"),
            }
        }
    }

    #[test]
    fn telemetry_selects_verified_directml_adapter_for_numeric_pin_and_keeps_vulkan_unknown() {
        let inventory = HardwareInventory {
            os: "windows".into(),
            adapters: vec![
                GpuAdapterInfo {
                    id: "dxgi-0".into(),
                    platform_index: 0,
                    directml_available: true,
                    vulkan_available: true,
                    ..Default::default()
                },
                GpuAdapterInfo {
                    id: "dxgi-1".into(),
                    platform_index: 1,
                    directml_available: true,
                    vulkan_available: true,
                    ..Default::default()
                },
            ],
            cpu: audio_graph_local_compute::CpuInfo {
                physical_cores: 8,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut settings = LocalComputeSettings {
            backend: ComputeBackend::DirectMl,
            adapter_index: Some(0),
            ..Default::default()
        };
        let dml_bindings = [
            audio_graph_local_compute::BackendCapability::default_adapter(ComputeBackend::DirectMl),
        ];
        let directml_profile = select_execution_profile_with_inventory(
            &settings,
            &inventory,
            WorkloadKind::DiarizationLive,
            &dml_bindings,
        );
        assert_eq!(directml_profile.resolved_backend, ComputeBackend::DirectMl);
        assert_eq!(directml_profile.adapter_id, None);
        let selected =
            select_telemetry_adapter(&settings, &[directml_profile], &inventory.adapters);
        assert_eq!(selected.map(|a| a.id.as_str()), Some("dxgi-0"));

        // An unverified Vulkan numeric pin falls back to CPU and keeps telemetry unknown.
        settings.backend = ComputeBackend::Vulkan;
        let vk_bindings = [
            audio_graph_local_compute::BackendCapability::default_adapter(ComputeBackend::Vulkan),
        ];
        let cpu_profile = select_execution_profile_with_inventory(
            &settings,
            &inventory,
            WorkloadKind::Llm,
            &vk_bindings,
        );
        assert_eq!(cpu_profile.resolved_backend, ComputeBackend::Cpu);
        assert_eq!(
            select_telemetry_adapter(&settings, &[cpu_profile], &inventory.adapters)
                .map(|a| a.id.as_str()),
            None
        );

        // No numeric pin defaults to the first inventory adapter.
        settings.adapter_index = None;
        assert_eq!(
            select_telemetry_adapter(&settings, &[], &inventory.adapters).map(|a| a.id.as_str()),
            Some("dxgi-0")
        );
    }
}
