//! Local inference memory and CPU admission.

mod budget;
mod probe;
mod profile;
mod scheduler;

pub use budget::{MIB, MemoryKind, VramBudget, VramProbe};
pub use probe::PlatformVramProbe;
pub use profile::{
    BackendCapability, ComputeBackend, ComputePrecision, ExecutionProfile, GpuLayerBudget,
    LocalComputeSettings, PerformanceTier, WorkloadKind, physical_cores, resolve_execution_profile,
};
pub use scheduler::{
    Allocation, GpuPolicy, IdleResident, LocalResourceScheduler, Priority, Request, ResidentLease,
    ThreadPartition,
};
