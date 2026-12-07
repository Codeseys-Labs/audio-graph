use crate::{Allocation, MIB};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComputeBackend {
    #[default]
    Auto,
    Cpu,
    Metal,
    Vulkan,
    Cuda,
    DirectMl,
    CoreMl,
    WindowsMl,
}

impl ComputeBackend {
    fn supports_os(self, os: &str) -> bool {
        match self {
            Self::Cpu | Self::Auto => true,
            Self::Metal | Self::CoreMl => os == "macos",
            Self::DirectMl | Self::WindowsMl => os == "windows",
            Self::Cuda | Self::Vulkan => matches!(os, "windows" | "linux"),
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    Vad,
    SttLive,
    SttBatch,
    DiarizationLive,
    DiarizationRefine,
    Llm,
    Decision,
    Embeddings,
    Tts,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceTier {
    LowPower,
    #[default]
    Balanced,
    MaxPerformance,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct LocalComputeSettings {
    pub backend: ComputeBackend,
    pub preferred_adapter_id: Option<String>,
    pub adapter_index: Option<u32>,
    pub performance_tier: PerformanceTier,
    pub max_vram_fraction: f32,
    pub vram_budget_mib: Option<u64>,
    #[serde(alias = "cpu_threads")]
    pub max_cpu_threads: Option<u16>,
    /// Permission for a downloadable CUDA runtime pack. A compiled CUDA backend
    /// does not require downloading a pack.
    pub allow_cuda_pack: bool,
    pub per_workload_override: BTreeMap<WorkloadKind, ComputeBackend>,
}

impl LocalComputeSettings {
    fn memory_fallback(
        &self,
        capacity: Option<u64>,
        allocation: Option<&Allocation>,
    ) -> Option<&'static str> {
        if self.vram_budget_mib == Some(0) || self.max_vram_fraction == 0.0 {
            return Some("configured VRAM limit is zero");
        }
        if !(0.0..=1.0).contains(&self.max_vram_fraction) {
            return Some("configured VRAM fraction must be between zero and one");
        }
        // Settings-only profiles have no model allocation to compare yet.
        let allocation = allocation?;
        if self
            .vram_budget_mib
            .is_some_and(|mib| allocation.vram > mib.saturating_mul(MIB))
        {
            return Some("scheduler allocation exceeds the configured VRAM budget");
        }
        match capacity {
            Some(total)
                if allocation.vram as f64 > total as f64 * f64::from(self.max_vram_fraction) =>
            {
                Some("scheduler allocation exceeds the configured VRAM fraction")
            }
            None if self.max_vram_fraction != DEFAULT_VRAM_FRACTION => {
                Some("adapter capacity is unknown for the configured VRAM fraction")
            }
            _ => None,
        }
    }
}

const DEFAULT_VRAM_FRACTION: f32 = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    0.60
} else {
    0.75
};

impl Default for LocalComputeSettings {
    fn default() -> Self {
        Self {
            backend: ComputeBackend::Auto,
            preferred_adapter_id: None,
            adapter_index: None,
            performance_tier: PerformanceTier::Balanced,
            max_vram_fraction: DEFAULT_VRAM_FRACTION,
            vram_budget_mib: None,
            max_cpu_threads: None,
            allow_cuda_pack: false,
            per_workload_override: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuLayerBudget {
    All,
    Partial(u32),
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputePrecision {
    /// Retain the checkpoint/runtime's native precision or mixed quantization.
    ModelDefault,
    Fp32,
    Bf16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutionProfile {
    pub workload: WorkloadKind,
    pub resolved_backend: ComputeBackend,
    pub adapter_id: Option<String>,
    pub precision: ComputePrecision,
    pub n_gpu_layers: GpuLayerBudget,
    pub cpu_threads: u16,
    pub fixed_shape_padding: bool,
    pub fallback_reason: Option<String>,
}

pub fn physical_cores() -> usize {
    num_cpus::get_physical()
}

/// A backend selectable by this loader. An adapter index is local to that backend.
#[derive(Debug, Clone, Copy)]
pub struct BackendCapability<'a> {
    pub backend: ComputeBackend,
    pub adapter_index: u32,
    pub adapter_id: Option<&'a str>,
    /// Physical capacity when the producer has identified this adapter.
    pub memory_bytes: Option<u64>,
}

impl BackendCapability<'_> {
    pub const fn default_adapter(backend: ComputeBackend) -> Self {
        Self {
            backend,
            adapter_index: 0,
            adapter_id: None,
            memory_bytes: None,
        }
    }
}

/// `compiled` lists GPU backends the specific loader can select, in preference
/// order. It can be intersected with a native device inventory before resolving.
/// Allocation layer counts are upper bounds, and zero workers means disabled.
pub fn resolve_execution_profile(
    settings: &LocalComputeSettings,
    compiled: &[BackendCapability<'_>],
    os: &str,
    physical_cores: usize,
    workload: WorkloadKind,
    allocation: Option<&Allocation>,
) -> ExecutionProfile {
    use ComputeBackend::*;
    let requested = settings
        .per_workload_override
        .get(&workload)
        .copied()
        .unwrap_or(settings.backend);
    let matches_adapter = |c: &BackendCapability| {
        settings.adapter_index.is_none_or(|i| i == c.adapter_index)
            && settings
                .preferred_adapter_id
                .as_deref()
                .is_none_or(|id| Some(id) == c.adapter_id)
    };
    let candidate = compiled.iter().find(|c| {
        !matches!(c.backend, Auto | Cpu)
            && c.backend.supports_os(os)
            && (requested == Auto || requested == c.backend)
            && matches_adapter(c)
    });
    let selected = if requested == Auto {
        if settings.performance_tier == PerformanceTier::LowPower {
            Cpu
        } else {
            candidate.map_or(Cpu, |c| c.backend)
        }
    } else {
        requested
    };
    let reason = if requested == Auto
        && selected == Cpu
        && candidate.is_none()
        && (settings.adapter_index.is_some() || settings.preferred_adapter_id.is_some())
    {
        Some("requested adapter is unavailable for this loader")
    } else if selected == Cpu {
        None
    } else if workload == WorkloadKind::Vad {
        Some("VAD is pinned to CPU")
    } else if !selected.supports_os(os) {
        Some("backend is unavailable on this operating system")
    } else if settings.preferred_adapter_id.is_none()
        && !compiled.iter().any(|c| c.backend == selected)
    {
        Some("backend is unavailable for this loader in this build")
    } else if candidate.is_none() {
        // An ID pin needs a loader binding even when native enumeration is empty.
        Some("loader cannot verify the requested adapter")
    } else if allocation.is_some_and(|a| a.n_gpu_layers == 0) {
        Some("scheduler allocated CPU only")
    } else {
        settings.memory_fallback(candidate.and_then(|c| c.memory_bytes), allocation)
    };
    let backend = if reason.is_some() { Cpu } else { selected };
    let max_threads = settings.max_cpu_threads.unwrap_or(8).max(1);
    let host_workers = physical_cores
        .saturating_sub(2)
        .clamp(1, usize::from(u16::MAX)) as u16;
    let workers = allocation.map_or(host_workers, |a| match workload {
        WorkloadKind::SttLive | WorkloadKind::SttBatch => a.threads.whisper,
        // The single llama admission slot represents the actor, not its inference pool.
        WorkloadKind::Llm => host_workers,
        WorkloadKind::Decision if matches!(backend, Metal) || a.threads.ort == 0 => {
            a.threads.scoped_rayon
        }
        _ => a.threads.ort,
    });
    ExecutionProfile {
        workload,
        resolved_backend: backend,
        adapter_id: candidate
            .filter(|_| backend != Cpu)
            .and_then(|c| c.adapter_id.map(str::to_owned)),
        precision: ComputePrecision::ModelDefault,
        n_gpu_layers: if backend == Cpu {
            GpuLayerBudget::None
        } else {
            allocation.map_or(GpuLayerBudget::All, |a| {
                GpuLayerBudget::Partial(a.n_gpu_layers)
            })
        },
        cpu_threads: if workload == WorkloadKind::Vad {
            1
        } else {
            workers.min(max_threads)
        },
        fixed_shape_padding: backend == DirectMl,
        fallback_reason: reason.map(|reason| format!("{selected:?}: {reason}")),
    }
}
