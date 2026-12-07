use super::*;
use ComputeBackend::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

fn adapter(id: &str, vendor: u32, gib: u64) -> GpuAdapterInfo {
    GpuAdapterInfo {
        id: id.into(),
        vendor_id: Some(vendor),
        dedicated_vram_bytes: Some(gib << 30),
        unified_memory: Some(false),
        vulkan_available: true,
        ..Default::default()
    }
}

fn inventory(os: &str, adapters: Vec<GpuAdapterInfo>) -> HardwareInventory {
    HardwareInventory {
        os: os.into(),
        adapters,
        cpu: CpuInfo {
            physical_cores: 8,
            logical_cores: 16,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn resolve(
    inventory: &HardwareInventory,
    requested: ComputeBackend,
    compiled: &[ComputeBackend],
) -> ExecutionProfile {
    select_execution_profile_with_inventory(
        &LocalComputeSettings {
            backend: requested,
            ..Default::default()
        },
        inventory,
        WorkloadKind::Llm,
        &compiled
            .iter()
            .copied()
            .map(BackendCapability::default_adapter)
            .collect::<Vec<_>>(),
    )
}

#[test]
fn nvidia_driver_floor_gates_cuda_and_preserves_vulkan_preference() {
    let mut inv = inventory("linux", vec![adapter("gpu", 0x10de, 32)]);
    for (version, eligible) in [
        (None, false),
        (Some(""), false),
        (Some("unknown"), false),
        (Some("579.99"), false),
        (Some("580.0"), true),
        (Some("601.1"), true),
    ] {
        inv.drivers.cuda_runtime_eligible = cuda_eligible(version);
        assert_eq!(inv.drivers.cuda_runtime_eligible, eligible);
        assert_eq!(
            resolve(&inv, Auto, &[Vulkan, Cuda]).resolved_backend,
            Vulkan
        );
        let explicit = resolve(&inv, Cuda, &[Vulkan, Cuda]);
        if eligible {
            assert_eq!(explicit.resolved_backend, Cuda);
            assert_eq!(explicit.fallback_reason, None);
        } else {
            assert_eq!(explicit.resolved_backend, Cpu);
            assert!(explicit.fallback_reason.unwrap().contains("580"));
        }
    }
}

#[test]
fn amd_and_intel_use_only_compatible_adapters_and_compiled_loaders() {
    let amd = adapter("amd", 0x1002, 8);
    let intel = GpuAdapterInfo {
        directml_available: true,
        ..adapter("intel", 0x8086, 4)
    };
    let inv = inventory("windows", vec![amd, intel]);
    let amd_binding = BackendCapability {
        adapter_id: Some("amd"),
        ..BackendCapability::default_adapter(Vulkan)
    };
    let intel_binding = BackendCapability {
        adapter_id: Some("intel"),
        ..BackendCapability::default_adapter(DirectMl)
    };
    let vulkan = select_execution_profile_with_inventory(
        &LocalComputeSettings {
            preferred_adapter_id: Some("amd".into()),
            ..Default::default()
        },
        &inv,
        WorkloadKind::Llm,
        &[amd_binding, intel_binding],
    );
    assert_eq!(
        (vulkan.resolved_backend, vulkan.adapter_id.as_deref()),
        (Vulkan, Some("amd"))
    );
    let ort = select_execution_profile_with_inventory(
        &LocalComputeSettings::default(),
        &inv,
        WorkloadKind::DiarizationLive,
        &[intel_binding, BackendCapability::default_adapter(Cuda)],
    );
    assert_eq!(
        (ort.resolved_backend, ort.adapter_id.as_deref()),
        (DirectMl, Some("intel"))
    );
    assert!(ort.fixed_shape_padding);
    assert!(
        resolve(&inv, Cuda, &[Vulkan])
            .fallback_reason
            .unwrap()
            .contains("compiled")
    );
    let pinned = LocalComputeSettings {
        preferred_adapter_id: Some("amd".into()),
        ..Default::default()
    };
    let missing = select_execution_profile_with_inventory(
        &pinned,
        &inv,
        WorkloadKind::DiarizationLive,
        &[intel_binding],
    );
    assert_eq!(missing.resolved_backend, Cpu);
    assert!(missing.fallback_reason.unwrap().contains("adapter"));
}

#[test]
fn numeric_pins_require_a_known_loader_ordinal_on_mixed_systems() {
    let intel = GpuAdapterInfo {
        platform_index: 2,
        directml_available: true,
        ..adapter("intel", 0x8086, 4)
    };
    let inv = inventory("windows", vec![adapter("amd", 0x1002, 8), intel]);
    let settings = LocalComputeSettings {
        adapter_index: Some(2),
        ..Default::default()
    };
    let profile = |backends: &[BackendCapability<'_>]| {
        select_execution_profile_with_inventory(&settings, &inv, WorkloadKind::SttLive, backends)
    };
    let vulkan = BackendCapability::default_adapter(Vulkan);
    let ort = profile(&[
        vulkan,
        BackendCapability {
            adapter_index: 2,
            adapter_id: Some("intel"),
            ..BackendCapability::default_adapter(DirectMl)
        },
    ]);
    assert_eq!(
        (ort.resolved_backend, ort.adapter_id.as_deref()),
        (DirectMl, Some("intel"))
    );
    let unknown = profile(&[vulkan]);
    assert_eq!(unknown.resolved_backend, Cpu);
    assert!(unknown.fallback_reason.unwrap().contains("cannot verify"));
}

#[test]
fn a_single_inventory_gpu_does_not_prove_vulkan_ordinal_zero() {
    let inv = inventory("linux", vec![adapter("gpu", 0x1002, 8)]);
    let settings = LocalComputeSettings {
        adapter_index: Some(0),
        ..Default::default()
    };
    let profile = select_execution_profile_with_inventory(
        &settings,
        &inv,
        WorkloadKind::Llm,
        &[BackendCapability::default_adapter(Vulkan)],
    );
    assert_eq!(profile.resolved_backend, Cpu);
    assert!(profile.fallback_reason.unwrap().contains("cannot verify"));
    assert_eq!(resolve(&inv, Auto, &[Vulkan]).resolved_backend, Vulkan);
}

#[test]
fn doctor_matches_idless_loader_bindings_for_ort_and_ggml() {
    use WorkloadKind::*;
    let gpu = GpuAdapterInfo {
        directml_available: true,
        ..adapter("gpu", 0x1002, 8)
    };
    let inv = inventory("windows", vec![gpu]);
    for (workload, backend) in [
        (DiarizationLive, DirectMl),
        (Llm, Vulkan),
        (SttLive, Vulkan),
        (SttBatch, Vulkan),
    ] {
        let bindings = [BackendCapability::default_adapter(backend)];
        for requested in [Auto, backend] {
            for pin in [None, Some("gpu".to_owned())] {
                let settings = LocalComputeSettings {
                    backend: requested,
                    preferred_adapter_id: pin,
                    ..Default::default()
                };
                let doctor =
                    select_execution_profile_with_inventory(&settings, &inv, workload, &bindings);
                let runtime = resolve_execution_profile(
                    &settings,
                    &bindings,
                    &inv.os,
                    inv.cpu.physical_cores,
                    workload,
                    None,
                );
                assert_eq!(doctor, runtime);
                if settings.preferred_adapter_id.is_some() {
                    // GGML may enumerate no usable devices even in a GPU-enabled build.
                    assert_eq!(
                        doctor,
                        resolve_execution_profile(
                            &settings,
                            &[],
                            &inv.os,
                            inv.cpu.physical_cores,
                            workload,
                            None
                        )
                    );
                    assert_eq!(doctor.resolved_backend, Cpu);
                    assert!(doctor.fallback_reason.unwrap().contains("adapter"));
                } else {
                    assert_eq!(doctor.resolved_backend, backend);
                    assert_eq!(doctor.adapter_id, None);
                }
            }
        }
    }
}

#[test]
fn apple_silicon_uses_metal_or_coreml_for_the_respective_loader() {
    let mut inv = inventory(
        "macos",
        vec![GpuAdapterInfo {
            id: "apple".into(),
            unified_memory: Some(true),
            recommended_working_set_bytes: Some(16 << 30),
            ..Default::default()
        }],
    );
    inv.cpu.performance_cores = Some(6);
    inv.cpu.efficiency_cores = Some(2);
    inv.cpu.simd.neon = true;
    inv.drivers.metal_available = true;
    inv.drivers.coreml_ane_available = true;
    let metal = resolve(&inv, Auto, &[Metal]);
    assert_eq!(metal.resolved_backend, Metal);
    assert_eq!(metal.cpu_threads, 6);
    assert_eq!(resolve(&inv, Auto, &[CoreMl]).resolved_backend, CoreMl);
    inv.drivers.coreml_ane_available = false;
    assert_eq!(resolve(&inv, Auto, &[CoreMl]).resolved_backend, Cpu);
    assert_eq!(resolve(&inv, Auto, &[Metal]).resolved_backend, Metal);
}

#[test]
fn headless_auto_explains_fallback_and_deliberate_cpu_is_quiet() {
    let inv = inventory("linux", vec![]);
    let auto = resolve(&inv, Auto, &[Vulkan]);
    assert_eq!(auto.resolved_backend, Cpu);
    assert!(auto.fallback_reason.unwrap().contains("no hardware GPU"));
    assert_eq!(resolve(&inv, Cpu, &[Vulkan]).fallback_reason, None);
    let low = LocalComputeSettings {
        performance_tier: PerformanceTier::LowPower,
        ..Default::default()
    };
    let quiet = select_execution_profile_with_inventory(
        &low,
        &inv,
        WorkloadKind::SttLive,
        &[BackendCapability::default_adapter(Vulkan)],
    );
    assert_eq!(quiet.resolved_backend, Cpu);
    assert_eq!(quiet.fallback_reason, None);
}

#[derive(Default)]
struct Mock {
    key: RefCell<ProbeCacheKey>,
    calls: Cell<usize>,
    used: Cell<u64>,
}

impl HardwareProbe for Rc<Mock> {
    fn scan(&self, version: &str) -> (ProbeCacheKey, Vec<GpuAdapterInfo>) {
        let mut key = self.key.borrow().clone();
        key.app_version = version.into();
        let adapters = key
            .adapter_luids
            .iter()
            .map(|id| GpuAdapterInfo {
                id: id.clone(),
                used_vram_bytes: Some(self.used.get()),
                ..Default::default()
            })
            .collect();
        (key, adapters)
    }
    fn inspect(
        &self,
        cache_key: ProbeCacheKey,
        adapters: Vec<GpuAdapterInfo>,
    ) -> HardwareInventory {
        self.calls.set(self.calls.get() + 1);
        HardwareInventory {
            cache_key,
            adapters,
            ..Default::default()
        }
    }
}

#[test]
fn cache_invalidates_each_identity_component_and_refreshes_live_usage_on_hit() {
    let probe = Rc::new(Mock::default());
    probe.key.borrow_mut().adapter_luids.push("a".into());
    let cache = CachedHardwareProbe::new(probe.clone());
    cache.inventory("1");
    probe.used.set(42);
    assert_eq!(cache.inventory("1").adapters[0].used_vram_bytes, Some(42));
    assert_eq!(probe.calls.get(), 1);
    cache.inventory("2");
    assert_eq!(probe.calls.get(), 2);
    probe.key.borrow_mut().os_build = "26100".into();
    cache.inventory("2");
    assert_eq!(probe.calls.get(), 3);
    probe.key.borrow_mut().adapter_luids.push("b".into());
    cache.inventory("2");
    assert_eq!(probe.calls.get(), 4);
    probe.key.borrow_mut().driver_versions.push("580".into());
    cache.inventory("2");
    cache.inventory("2");
    assert_eq!(probe.calls.get(), 5);
}

#[test]
fn native_probe_runs_without_requiring_an_accelerator() {
    let cache = CachedHardwareProbe::<PlatformHardwareProbe>::default();
    let inv = cache.inventory("test");
    assert!(inv.cpu.physical_cores > 0 && inv.cpu.logical_cores > 0);
    assert_eq!(
        inv.cache_key.adapter_luids,
        inv.adapters
            .iter()
            .map(|a| a.id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(cache.inventory("test").os, std::env::consts::OS);
}
