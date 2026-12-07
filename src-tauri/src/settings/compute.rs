use audio_graph_local_compute::{
    BackendCapability, ExecutionProfile, LocalComputeSettings, WorkloadKind, physical_cores,
    resolve_execution_profile,
};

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
pub(crate) fn ggml_profile(
    settings: &LocalComputeSettings,
    workload: WorkloadKind,
    devices: impl IntoIterator<Item = (usize, String)>,
) -> (ExecutionProfile, Option<usize>) {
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
    let capabilities: Vec<BackendCapability<'static>> =
        entries.iter().map(|(cap, _)| *cap).collect();
    let profile = profile(settings, workload, &capabilities);
    let index = entries
        .iter()
        .find(|(c, _)| {
            c.backend == profile.resolved_backend
                && settings.adapter_index.is_none_or(|i| i == c.adapter_index)
        })
        .map(|(_, idx)| *idx);
    log_placement(&profile);
    (profile, index)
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
