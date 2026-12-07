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

/// Native ggml indices differ between Whisper (GPU-only ordinals) and llama
/// (all registered devices). Keep the index from the binding that will use it.
#[cfg(any(feature = "llm-llama", feature = "asr-whisper"))]
pub(crate) fn ggml_profile(
    settings: &LocalComputeSettings,
    workload: WorkloadKind,
    devices: impl IntoIterator<Item = (usize, String)>,
) -> (ExecutionProfile, Option<usize>) {
    use audio_graph_local_compute::ComputeBackend;
    let mut capabilities: Vec<BackendCapability> = Vec::new();
    let mut indices = Vec::new();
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
        let adapter_index = capabilities.iter().filter(|c| c.backend == backend).count() as u32;
        capabilities.push(BackendCapability {
            backend,
            adapter_index,
            adapter_id: None,
            memory_bytes: None,
        });
        indices.push(index);
    }
    let profile = profile(settings, workload, &capabilities);
    let index = capabilities
        .iter()
        .position(|c| {
            c.backend == profile.resolved_backend
                && settings.adapter_index.is_none_or(|i| i == c.adapter_index)
        })
        .map(|i| indices[i]);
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
}
