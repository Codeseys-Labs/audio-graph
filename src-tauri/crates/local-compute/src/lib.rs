//! Local inference memory and CPU admission.

mod budget;
#[cfg(feature = "embed-onnx")]
pub mod embed;
mod hardware;
#[cfg(feature = "onnx-runtime")]
mod onnx;
mod probe;
mod profile;
mod scheduler;
pub mod vad;

pub use budget::{MIB, MemoryKind, VramBudget, VramProbe};
pub use hardware::{
    CachedHardwareProbe, CpuInfo, CpuSimdFlags, DriverCapabilities, GpuAdapterInfo,
    HardwareInventory, HardwareProbe, PlatformHardwareProbe, ProbeCacheKey,
    select_execution_profile_with_inventory,
};
#[cfg(feature = "onnx-runtime")]
pub use onnx::{LocalComputeRuntime, OnnxRuntimeError, SharedOnnxRuntime};
pub use probe::PlatformVramProbe;
pub use profile::{
    BackendCapability, ComputeBackend, ComputePrecision, ExecutionProfile, GpuLayerBudget,
    LocalComputeSettings, PerformanceTier, WorkloadKind, physical_cores, resolve_execution_profile,
};
pub use scheduler::{
    Allocation, GpuPolicy, IdleResident, LocalResourceScheduler, Priority, Request, ResidentLease,
    ResourceLedgerSnapshot, ThreadPartition,
};
