use audio_graph_local_compute::{
    Allocation, BackendCapability, ComputeBackend::*, GpuLayerBudget, LocalComputeSettings,
    ThreadPartition, WorkloadKind::*, resolve_execution_profile,
};

#[test]
fn explicit_backends_require_both_the_os_and_the_loader() {
    for (backend, os, wrong_os) in [
        (Metal, "macos", "windows"),
        (CoreMl, "macos", "linux"),
        (Vulkan, "linux", "macos"),
        (Cuda, "windows", "macos"),
        (DirectMl, "windows", "linux"),
        (WindowsMl, "windows", "macos"),
    ] {
        let settings = LocalComputeSettings {
            backend,
            ..Default::default()
        };
        let support = [BackendCapability::default_adapter(backend)];
        let resolve = |os, compiled: &[BackendCapability]| {
            resolve_execution_profile(&settings, compiled, os, 16, Decision, None)
        };
        let selected = resolve(os, &support);
        assert_eq!(selected.resolved_backend, backend);
        assert_eq!(selected.fixed_shape_padding, backend == DirectMl);
        assert_eq!(selected.n_gpu_layers, GpuLayerBudget::All);
        assert_eq!(selected.cpu_threads, 8);
        assert_eq!(selected.fallback_reason, None);
        for (profile, reason) in [
            (resolve(wrong_os, &support), "operating system"),
            (resolve(os, &[]), "loader"),
        ] {
            assert_eq!(profile.resolved_backend, Cpu);
            assert_eq!(profile.n_gpu_layers, GpuLayerBudget::None);
            assert!(!profile.fixed_shape_padding);
            assert!(profile.fallback_reason.unwrap().contains(reason));
        }
    }
}

#[test]
fn legacy_and_custom_settings_round_trip() {
    let default = LocalComputeSettings::default();
    assert_eq!(
        serde_json::from_str::<LocalComputeSettings>("{}").unwrap(),
        default
    );
    assert_eq!(default.backend, Auto);
    let mut custom = default.clone();
    custom.adapter_index = Some(1);
    custom.per_workload_override.insert(Llm, Vulkan);
    for settings in [default, custom] {
        let wire = serde_json::to_value(&settings).unwrap();
        assert_eq!(
            serde_json::from_value::<LocalComputeSettings>(wire).unwrap(),
            settings
        );
    }
}

#[test]
fn auto_respects_os_adapter_order_workload_override_and_pinned_vad() {
    let mut settings = LocalComputeSettings::default();
    let caps = [
        BackendCapability::default_adapter(Metal),
        BackendCapability {
            backend: Vulkan,
            adapter_index: 1,
            adapter_id: Some("card-1"),
            memory_bytes: None,
        },
    ];
    let resolve =
        |s: &LocalComputeSettings, w| resolve_execution_profile(s, &caps, "windows", 1, w, None);
    assert_eq!(resolve(&settings, Llm).resolved_backend, Vulkan);
    settings.preferred_adapter_id = Some("card-1".into());
    let matched = resolve(&settings, Llm);
    assert_eq!(matched.adapter_id.as_deref(), Some("card-1"));
    assert_eq!(matched.cpu_threads, 1);
    settings.per_workload_override.insert(Llm, Cpu);
    assert_eq!(resolve(&settings, Llm).resolved_backend, Cpu);
    assert_eq!(resolve(&settings, Llm).adapter_id, None);
    assert_eq!(resolve(&settings, Vad).resolved_backend, Cpu);
    assert!(
        resolve(&settings, Vad)
            .fallback_reason
            .unwrap()
            .contains("pinned")
    );
    settings.adapter_index = Some(2);
    assert!(
        resolve(&settings, SttLive)
            .fallback_reason
            .unwrap()
            .contains("adapter")
    );
}

#[test]
fn static_profiles_defer_positive_memory_limits_until_admission() {
    let caps = [BackendCapability::default_adapter(Vulkan)];
    for (budget, fraction, expected) in [
        (Some(16), 0.5, Vulkan),
        (Some(0), 0.5, Cpu),
        (None, 0.0, Cpu),
    ] {
        let settings = LocalComputeSettings {
            vram_budget_mib: budget,
            max_vram_fraction: fraction,
            ..Default::default()
        };
        let profile = resolve_execution_profile(&settings, &caps, "linux", 8, Llm, None);
        assert_eq!(profile.resolved_backend, expected);
        assert_eq!(
            profile.fallback_reason.as_deref(),
            (expected == Cpu).then_some("Vulkan: configured VRAM limit is zero")
        );
    }
}

#[test]
fn allocation_bounds_layers_and_selects_the_native_thread_partition() {
    let caps = [BackendCapability {
        memory_bytes: Some(64 << 20),
        ..BackendCapability::default_adapter(Vulkan)
    }];
    let settings = LocalComputeSettings {
        max_cpu_threads: Some(4),
        ..Default::default()
    };
    let mut allocation = Allocation {
        n_gpu_layers: 7,
        ram: 0,
        vram: 32 << 20,
        threads: ThreadPartition {
            llama: 3,
            whisper: 6,
            ort: 2,
            scoped_rayon: 0,
        },
    };
    let resolve = |a: &Allocation, s: &LocalComputeSettings, w| {
        resolve_execution_profile(s, &caps, "linux", 16, w, Some(a))
    };
    assert_eq!(
        resolve(&allocation, &settings, Llm).n_gpu_layers,
        GpuLayerBudget::Partial(7)
    );
    for (w, expected) in [(Llm, 3), (SttLive, 4), (DiarizationLive, 2)] {
        assert_eq!(resolve(&allocation, &settings, w).cpu_threads, expected);
    }
    let limited = LocalComputeSettings {
        vram_budget_mib: Some(16),
        ..settings.clone()
    };
    assert_eq!(resolve(&allocation, &limited, Llm).resolved_backend, Cpu);
    assert_eq!(
        resolve(&allocation, &limited, Llm)
            .fallback_reason
            .as_deref(),
        Some("Vulkan: scheduler allocation exceeds the configured VRAM budget")
    );
    for (fraction, expected) in [(0.5, Vulkan), (0.49, Cpu), (f32::NAN, Cpu)] {
        let limited = LocalComputeSettings {
            max_vram_fraction: fraction,
            ..settings.clone()
        };
        assert_eq!(
            resolve(&allocation, &limited, Llm).resolved_backend,
            expected
        );
    }
    allocation.n_gpu_layers = 0;
    let spill = resolve(&allocation, &settings, Llm);
    assert_eq!(spill.resolved_backend, Cpu);
    assert_eq!(spill.n_gpu_layers, GpuLayerBudget::None);
    assert!(spill.fallback_reason.unwrap().contains("scheduler"));
}
