use crate::{
    BackendCapability, ComputeBackend, ExecutionProfile, LocalComputeSettings, PerformanceTier,
    WorkloadKind, resolve_execution_profile,
};
use serde::Serialize;
use std::sync::Mutex;

#[cfg(test)]
mod tests;

#[cfg(any(windows, target_os = "linux"))]
mod pc;
#[cfg(target_os = "linux")]
pub(crate) use pc::pci_id;
#[cfg(windows)]
pub(crate) use platform::luid;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProbeCacheKey {
    pub app_version: String,
    pub os_build: String,
    /// DXGI LUID, Metal registry ID, or DRM device identity in enumeration order.
    pub adapter_luids: Vec<String>,
    pub driver_versions: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CpuSimdFlags {
    pub avx2: bool,
    pub fma: bool,
    pub avx512f: bool,
    pub neon: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CpuInfo {
    pub logical_cores: usize,
    pub physical_cores: usize,
    pub performance_cores: Option<u32>,
    pub efficiency_cores: Option<u32>,
    pub simd: CpuSimdFlags,
}

impl CpuInfo {
    fn detect() -> Self {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        let simd = CpuSimdFlags {
            avx2: std::arch::is_x86_feature_detected!("avx2"),
            fma: std::arch::is_x86_feature_detected!("fma"),
            avx512f: std::arch::is_x86_feature_detected!("avx512f"),
            neon: false,
        };
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
        let simd = CpuSimdFlags {
            #[cfg(target_arch = "aarch64")]
            neon: std::arch::is_aarch64_feature_detected!("neon"),
            ..Default::default()
        };
        Self {
            physical_cores: crate::physical_cores(),
            logical_cores: num_cpus::get(),
            simd,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuAdapterInfo {
    pub id: String,
    pub name: String,
    pub platform_index: u32,
    pub vendor_id: Option<u32>,
    pub device_id: Option<u32>,
    pub dedicated_vram_bytes: Option<u64>,
    pub used_vram_bytes: Option<u64>,
    pub shared_memory_bytes: Option<u64>,
    pub recommended_working_set_bytes: Option<u64>,
    pub unified_memory: Option<bool>,
    pub driver_version: Option<String>,
    pub vulkan_available: bool,
    pub directml_available: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DriverCapabilities {
    pub vulkan_available: bool,
    pub cuda_driver_version: Option<String>,
    pub cuda_runtime_eligible: bool,
    pub directml_available: bool,
    pub metal_available: bool,
    pub coreml_ane_available: bool,
    pub winml_available: bool,
}

#[cfg(any(windows, target_os = "linux", test))]
fn cuda_eligible(version: Option<&str>) -> bool {
    version
        .and_then(|v| v.split('.').next()?.parse::<u32>().ok())
        .is_some_and(|major| major >= 580)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HardwareInventory {
    pub os: String,
    pub cache_key: ProbeCacheKey,
    pub adapters: Vec<GpuAdapterInfo>,
    pub cpu: CpuInfo,
    pub drivers: DriverCapabilities,
}

pub trait HardwareProbe {
    /// Only identity and low-cost OS descriptors. No inference runtime initialization.
    fn scan(&self, app_version: &str) -> (ProbeCacheKey, Vec<GpuAdapterInfo>);
    fn inspect(&self, key: ProbeCacheKey, adapters: Vec<GpuAdapterInfo>) -> HardwareInventory;
}

#[derive(Default)]
pub struct PlatformHardwareProbe;

impl HardwareProbe for PlatformHardwareProbe {
    fn scan(&self, app_version: &str) -> (ProbeCacheKey, Vec<GpuAdapterInfo>) {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        let (os_build, adapters) = platform::scan();
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let (os_build, adapters) = (String::new(), Vec::<GpuAdapterInfo>::new());
        let key = ProbeCacheKey {
            app_version: app_version.into(),
            os_build,
            adapter_luids: adapters.iter().map(|a| a.id.clone()).collect(),
            driver_versions: adapters
                .iter()
                .map(|a| a.driver_version.clone().unwrap_or_default())
                .collect(),
        };
        (key, adapters)
    }

    fn inspect(&self, key: ProbeCacheKey, adapters: Vec<GpuAdapterInfo>) -> HardwareInventory {
        let inventory = HardwareInventory {
            os: std::env::consts::OS.into(),
            cache_key: key,
            adapters,
            cpu: CpuInfo::detect(),
            drivers: DriverCapabilities::default(),
        };
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        return platform::inspect(inventory);
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        inventory
    }
}

#[derive(Default)]
pub struct CachedHardwareProbe<P = PlatformHardwareProbe> {
    probe: P,
    last: Mutex<Option<HardwareInventory>>,
}

impl<P: HardwareProbe> CachedHardwareProbe<P> {
    pub fn new(probe: P) -> Self {
        Self {
            probe,
            last: Mutex::default(),
        }
    }
    pub fn inventory(&self, app_version: &str) -> HardwareInventory {
        let mut last = self.last.lock().unwrap_or_else(|error| error.into_inner());
        let (key, adapters) = self.probe.scan(app_version);
        if let Some(cached) = last.as_mut()
            && cached.cache_key == key
        {
            for (old, fresh) in cached.adapters.iter_mut().zip(adapters) {
                old.used_vram_bytes = fresh.used_vram_bytes;
                old.platform_index = fresh.platform_index;
            }
            return cached.clone();
        }
        let inventory = self.probe.inspect(key, adapters);
        *last = Some(inventory.clone());
        inventory
    }
}

fn supports(inventory: &HardwareInventory, a: &GpuAdapterInfo, backend: ComputeBackend) -> bool {
    use ComputeBackend::*;
    let d = &inventory.drivers;
    match backend {
        Vulkan => a.vulkan_available,
        Cuda => a.vendor_id == Some(0x10de) && d.cuda_runtime_eligible,
        DirectMl => a.directml_available,
        WindowsMl => d.winml_available && a.directml_available,
        Metal => d.metal_available,
        CoreMl => d.coreml_ane_available && a.unified_memory == Some(true),
        Cpu | Auto => false,
    }
}

/// Intersect the loader's bindings with the hardware inventory. An inventory
/// ID alone does not give a loader the ability to select that physical device.
pub fn select_execution_profile_with_inventory(
    settings: &LocalComputeSettings,
    inventory: &HardwareInventory,
    workload: WorkloadKind,
    compiled: &[BackendCapability<'_>],
) -> ExecutionProfile {
    use ComputeBackend::*;
    let resolve = |bindings: &[BackendCapability<'_>]| {
        resolve_execution_profile(
            settings,
            bindings,
            &inventory.os,
            inventory.cpu.physical_cores,
            workload,
            None,
        )
    };
    if let Some(id) = settings.preferred_adapter_id.as_deref()
        && !compiled
            .iter()
            .any(|binding| binding.adapter_id == Some(id))
    {
        return resolve(compiled);
    }
    let requested = settings
        .per_workload_override
        .get(&workload)
        .copied()
        .unwrap_or(settings.backend);
    let mut unknown_index = false;
    let mut capabilities = Vec::new();
    for binding in compiled
        .iter()
        .filter(|b| requested == Auto || requested == b.backend)
    {
        let backend = binding.backend;
        for a in inventory.adapters.iter().filter(|a| {
            binding.adapter_id.is_none_or(|id| id == a.id) && supports(inventory, a, backend)
        }) {
            // Even a single hardware GPU may follow a software device in a
            // loader's enumeration. Only DXGI or an identified binding proves an ordinal.
            if settings.adapter_index.is_some()
                && backend != DirectMl
                && binding.adapter_id.is_none()
            {
                unknown_index = true;
                continue;
            }
            if backend == DirectMl && binding.adapter_index != a.platform_index {
                continue;
            }
            capabilities.push(BackendCapability {
                memory_bytes: a.recommended_working_set_bytes.or(a.dedicated_vram_bytes),
                ..*binding
            });
        }
    }
    let mut profile = resolve(&capabilities);
    if profile.resolved_backend == Cpu
        && requested != Cpu
        && workload != WorkloadKind::Vad
        && !(requested == Auto && settings.performance_tier == PerformanceTier::LowPower)
        && capabilities.is_empty()
    {
        let reason = if unknown_index {
            "cannot verify the loader's adapter index from the hardware inventory"
        } else if compiled.is_empty()
            || (requested != Auto && !compiled.iter().any(|b| b.backend == requested))
        {
            "no matching GPU backend compiled for this workload"
        } else if inventory.adapters.is_empty() {
            "no hardware GPU adapter detected"
        } else if (requested == Cuda || matches!(compiled, [binding] if binding.backend == Cuda))
            && inventory
                .adapters
                .iter()
                .any(|a| a.vendor_id == Some(0x10de))
        {
            "CUDA requires a detected NVIDIA driver version 580 or newer"
        } else {
            "no compatible adapter and driver for the compiled backend(s)"
        };
        profile.fallback_reason = Some(format!("{requested:?}: {reason}"));
    }
    profile
}
